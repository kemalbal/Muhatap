//! Resumable HTTP downloads with progress and cancellation.
//!
//! Downloads go to `<dest>.part`; an interrupted download resumes with a `Range` request. The server's validator
//! (strong `ETag`, else `Last-Modified`) is kept in `<dest>.part.validator` and sent as `If-Range`, so a file that
//! changed upstream comes back whole (200) and the download starts over instead of mixing two versions. When a
//! SHA-256 is given the finished file is verified before the `.part` is renamed to `dest`.
//!
//! OWNER: setup agent.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadState {
    Queued,
    Downloading,
    Verifying,
    Extracting,
    Done,
    Failed(String),
    Cancelled,
}

/// Shared progress of one task; the UI polls it every frame.
#[derive(Debug)]
pub struct Progress {
    /// Total bytes (0 = unknown).
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub state: Mutex<DownloadState>,
    /// Smoothed bytes per second.
    pub speed: AtomicU64,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            total: AtomicU64::new(0),
            done: AtomicU64::new(0),
            state: Mutex::new(DownloadState::Queued),
            speed: AtomicU64::new(0),
        }
    }
}

impl Progress {
    /// 0.0..=1.0, or `None` when the total is unknown.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return None;
        }
        let done = self.done.load(Ordering::Relaxed);
        Some((done as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }

    pub fn state(&self) -> DownloadState {
        self.state.lock().map(|s| s.clone()).unwrap_or(DownloadState::Failed("poisoned".into()))
    }

    pub fn set_state(&self, s: DownloadState) {
        if let Ok(mut g) = self.state.lock() {
            *g = s;
        }
    }
}

/// A background job the UI can show and cancel.
#[derive(Debug)]
pub struct Task {
    pub label: String,
    pub progress: Arc<Progress>,
    pub cancel: Arc<AtomicBool>,
}

impl Task {
    /// Runs `job` on a new thread; its result sets the final state (Done / Failed / Cancelled).
    pub fn spawn(
        label: impl Into<String>,
        job: impl FnOnce(&Progress, &AtomicBool) -> Result<()> + Send + 'static,
    ) -> Arc<Task> {
        let task = Arc::new(Task {
            label: label.into(),
            progress: Arc::new(Progress::default()),
            cancel: Arc::new(AtomicBool::new(false)),
        });
        let (progress, cancel) = (task.progress.clone(), task.cancel.clone());
        let label = task.label.clone();
        std::thread::spawn(move || {
            let result = job(&progress, &cancel);
            let state = match result {
                Ok(()) => DownloadState::Done,
                Err(_) if cancel.load(Ordering::Relaxed) => DownloadState::Cancelled,
                Err(e) => {
                    log::warn!("task '{label}' failed: {e:#}");
                    DownloadState::Failed(format!("{e:#}"))
                }
            };
            progress.set_state(state);
        });
        task
    }
}

/// The `User-Agent` sent with every request: `Muhatap/<version>`.
pub fn user_agent() -> String {
    format!("Muhatap/{}", env!("CARGO_PKG_VERSION"))
}

/// An HTTP agent with connect/response timeouts. `global` bounds the whole request (use `None` for big downloads,
/// where only the connect and response-header phases are bounded).
pub(crate) fn agent(global: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(user_agent())
        .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_send_request(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_global(global)
        // 206/416 are handled by hand below.
        .http_status_as_error(false)
        .build()
        .into()
}

/// `<dest>.part`
fn part_path(dest: &Path) -> PathBuf {
    let mut name: OsString = dest.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// `<dest>.part.validator`: the `If-Range` value for resuming `<dest>.part`.
fn validator_path(dest: &Path) -> PathBuf {
    let mut name: OsString = dest.as_os_str().to_owned();
    name.push(".part.validator");
    PathBuf::from(name)
}

/// The value to send as `If-Range` later: a strong `ETag`, else `Last-Modified` (a weak ETag is not allowed there).
fn validator(headers: &ureq::http::HeaderMap) -> Option<String> {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty());
    get("etag").filter(|e| !e.starts_with("W/")).or_else(|| get("last-modified")).map(str::to_string)
}

/// Total size from `Content-Range: bytes a-b/total` (or `bytes */total`).
fn content_range_total(value: &str) -> Option<u64> {
    value.rsplit('/').next()?.trim().parse().ok()
}

/// Downloads `url` to `dest`. Sends a descriptive User-Agent ("Muhatap/<version>").
///
/// Data is written to `<dest>.part` and resumed from there when it already exists. A `.part` without a saved
/// validator (an older version wrote it) is resumed only when a SHA-256 will check the result; otherwise it is
/// started over. A cancelled or failed download keeps its `.part` so the next attempt can continue; a checksum
/// mismatch deletes it.
pub fn download(url: &str, dest: &Path, sha256: Option<&str>, progress: &Progress, cancel: &AtomicBool) -> Result<()> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let part = part_path(dest);
    let validator_file = validator_path(dest);
    let saved_validator =
        fs::read_to_string(&validator_file).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(0, Ordering::Relaxed);
    progress.speed.store(0, Ordering::Relaxed);
    progress.set_state(DownloadState::Downloading);

    let agent = agent(None);
    let mut start = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if start > 0 && saved_validator.is_none() && sha256.is_none() {
        start = 0; // nothing would notice a mix of two versions
    }
    let mut restarted = false;
    let mut resp = loop {
        let mut req = agent.get(url);
        if start > 0 {
            req = req.header("Range", format!("bytes={start}-"));
            if let Some(v) = &saved_validator {
                req = req.header("If-Range", v.as_str());
            }
        }
        let resp = req.call().with_context(|| format!("connecting to {url}"))?;
        let status = resp.status().as_u16();
        match status {
            200 | 206 => break resp,
            416 if start > 0 && !restarted => {
                // The partial file is as long as (or longer than) the resource. If the server confirms the size
                // matches, the file is complete; otherwise start over.
                let total =
                    resp.headers().get("content-range").and_then(|v| v.to_str().ok()).and_then(content_range_total);
                if total == Some(start) {
                    progress.total.store(start, Ordering::Relaxed);
                    progress.done.store(start, Ordering::Relaxed);
                    return finish(&part, dest, sha256, progress, cancel);
                }
                fs::remove_file(&part).with_context(|| format!("removing stale {}", part.display()))?;
                let _ = fs::remove_file(&validator_file);
                start = 0;
                restarted = true;
            }
            _ => bail!("HTTP {status} from {url}"),
        }
    };

    let status = resp.status().as_u16();
    let content_length = resp.body().content_length();
    let mut file = if status == 206 && start > 0 {
        let total = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(content_range_total)
            .or_else(|| content_length.map(|l| l + start));
        progress.total.store(total.unwrap_or(0), Ordering::Relaxed);
        OpenOptions::new().append(true).open(&part)
    } else {
        // Fresh download, the file changed upstream (If-Range did not match) or the server ignored the Range header
        // and sent the whole body: restart from zero, remembering this version's validator for a later resume.
        start = 0;
        progress.total.store(content_length.unwrap_or(0), Ordering::Relaxed);
        match validator(resp.headers()) {
            Some(v) => {
                let _ = fs::write(&validator_file, v);
            }
            None => {
                let _ = fs::remove_file(&validator_file);
            }
        }
        File::create(&part)
    }
    .with_context(|| format!("opening {}", part.display()))?;
    progress.done.store(start, Ordering::Relaxed);

    let mut reader = resp.body_mut().as_reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut done = start;
    let (mut window_start, mut window_bytes) = (Instant::now(), 0u64);
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let n = reader.read(&mut buf).with_context(|| format!("reading from {url} (after {done} bytes)"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).with_context(|| format!("writing {}", part.display()))?;
        done += n as u64;
        window_bytes += n as u64;
        progress.done.store(done, Ordering::Relaxed);
        let elapsed = window_start.elapsed();
        if elapsed >= Duration::from_millis(250) {
            let instant = window_bytes as f64 / elapsed.as_secs_f64();
            let prev = progress.speed.load(Ordering::Relaxed) as f64;
            let smoothed = if prev == 0.0 { instant } else { prev * 0.7 + instant * 0.3 };
            progress.speed.store(smoothed as u64, Ordering::Relaxed);
            (window_start, window_bytes) = (Instant::now(), 0);
        }
    }
    file.flush().with_context(|| format!("flushing {}", part.display()))?;
    drop(file);

    let total = progress.total.load(Ordering::Relaxed);
    if total == 0 {
        progress.total.store(done, Ordering::Relaxed);
    } else if done != total {
        bail!("connection closed early: got {done} of {total} bytes from {url} (will resume next time)");
    }
    progress.speed.store(0, Ordering::Relaxed);
    finish(&part, dest, sha256, progress, cancel)
}

/// Verifies the finished `.part` and moves it into place.
fn finish(part: &Path, dest: &Path, sha256: Option<&str>, progress: &Progress, cancel: &AtomicBool) -> Result<()> {
    let _ = fs::remove_file(validator_path(dest));
    if let Some(expected) = sha256 {
        progress.set_state(DownloadState::Verifying);
        let actual = sha256_file_cancellable(part, Some(cancel))?;
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            let _ = fs::remove_file(part);
            bail!("SHA-256 mismatch for {}: expected {expected}, got {actual}", dest.display());
        }
    }
    if dest.exists() {
        fs::remove_file(dest).with_context(|| format!("replacing {}", dest.display()))?;
    }
    fs::rename(part, dest).with_context(|| format!("moving {} to {}", part.display(), dest.display()))?;
    Ok(())
}

/// SHA-256 of a file, lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    sha256_file_cancellable(path, None)
}

pub(crate) fn sha256_file_cancellable(path: &Path, cancel: Option<&AtomicBool>) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            bail!("cancelled");
        }
        let n = file.read(&mut buf).with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::setup::testutil::{TestServer, payload};

    fn server(honor_range: bool) -> (TestServer, Vec<u8>) {
        let data = payload(300_000);
        let routes = HashMap::from([("/file.bin".to_string(), data.clone())]);
        (TestServer::start(routes, honor_range), data)
    }

    fn sha(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    #[test]
    fn full_download_with_checksum() {
        let (srv, data) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out").join("file.bin");
        let p = Progress::default();
        download(&srv.url("/file.bin"), &dest, Some(&sha(&data).to_uppercase()), &p, &AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);
        assert!(!part_path(&dest).exists());
        assert_eq!(p.total.load(Ordering::Relaxed), data.len() as u64);
        assert_eq!(p.done.load(Ordering::Relaxed), data.len() as u64);
        assert_eq!(p.fraction(), Some(1.0));
        assert_eq!(sha256_file(&dest).unwrap(), sha(&data));
    }

    #[test]
    fn resumes_from_partial_file() {
        let (srv, data) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        fs::write(part_path(&dest), &data[..100_000]).unwrap();
        let p = Progress::default();
        download(&srv.url("/file.bin"), &dest, Some(&sha(&data)), &p, &AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);
        assert_eq!(srv.ranges.lock().unwrap().as_slice(), [Some("bytes=100000-".to_string())]);
        assert_eq!(p.total.load(Ordering::Relaxed), data.len() as u64);
    }

    #[test]
    fn a_resume_sends_if_range_and_a_matching_file_continues() {
        let (srv, data) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        fs::write(part_path(&dest), &data[..100_000]).unwrap();
        fs::write(validator_path(&dest), &srv.etag).unwrap();
        download(&srv.url("/file.bin"), &dest, None, &Progress::default(), &AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);
        assert_eq!(srv.ranges.lock().unwrap().as_slice(), [Some("bytes=100000-".to_string())]);
        assert_eq!(srv.if_ranges.lock().unwrap().as_slice(), [Some(srv.etag.clone())]);
        assert!(!validator_path(&dest).exists(), "the validator goes with the finished download");
    }

    #[test]
    fn a_file_that_changed_upstream_starts_over() {
        let (srv, data) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        // Bytes of an older version of the file, with that version's validator.
        fs::write(part_path(&dest), vec![0xAA; 100_000]).unwrap();
        fs::write(validator_path(&dest), "\"older-version\"").unwrap();
        download(&srv.url("/file.bin"), &dest, Some(&sha(&data)), &Progress::default(), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data, "the 200 answer replaced the old bytes");
    }

    #[test]
    fn a_fresh_download_saves_the_validator_until_it_finishes() {
        let (srv, data) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        // A wrong checksum fails after the whole body: the .part is deleted, and so must the validator be by the
        // next success. Here: a cancelled first attempt keeps both for the resume.
        let cancel = AtomicBool::new(true);
        let err = download(&srv.url("/file.bin"), &dest, None, &Progress::default(), &cancel).unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert_eq!(fs::read_to_string(validator_path(&dest)).unwrap(), srv.etag);
        download(&srv.url("/file.bin"), &dest, Some(&sha(&data)), &Progress::default(), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);
        assert!(!validator_path(&dest).exists());
    }

    #[test]
    fn an_old_part_without_a_validator_is_resumed_only_when_a_checksum_follows() {
        let (srv, data) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        fs::write(part_path(&dest), &data[..1_000]).unwrap();
        download(&srv.url("/file.bin"), &dest, None, &Progress::default(), &AtomicBool::new(false)).unwrap();
        assert_eq!(srv.ranges.lock().unwrap().as_slice(), [None], "started over");
        assert_eq!(fs::read(&dest).unwrap(), data);
    }

    #[test]
    fn complete_part_file_is_accepted_via_416() {
        let (srv, data) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        fs::write(part_path(&dest), &data).unwrap();
        download(&srv.url("/file.bin"), &dest, Some(&sha(&data)), &Progress::default(), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);
    }

    #[test]
    fn restarts_when_server_ignores_range() {
        let (srv, data) = server(false);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        fs::write(part_path(&dest), b"garbage that must be discarded").unwrap();
        download(&srv.url("/file.bin"), &dest, Some(&sha(&data)), &Progress::default(), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);
    }

    #[test]
    fn sha_mismatch_deletes_part_and_fails() {
        let (srv, _) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        let err = download(
            &srv.url("/file.bin"),
            &dest,
            Some(&"0".repeat(64)),
            &Progress::default(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
        assert!(!dest.exists());
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn http_error_has_context() {
        let (srv, _) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let err =
            download(&srv.url("/missing"), &dir.path().join("x"), None, &Progress::default(), &AtomicBool::new(false))
                .unwrap_err();
        assert!(format!("{err:#}").contains("HTTP 404"), "{err:#}");
    }

    #[test]
    fn unreachable_server_has_context() {
        let dir = tempfile::tempdir().unwrap();
        let err = download(
            "http://127.0.0.1:1/x",
            &dir.path().join("x"),
            None,
            &Progress::default(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("connecting to"), "{err:#}");
    }

    #[test]
    fn cancel_via_task_keeps_part_and_reports_cancelled() {
        let (srv, _) = server(true);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        let (url, d) = (srv.url("/file.bin"), dest.clone());
        let task = Task::spawn("test", move |p, cancel| {
            cancel.store(true, Ordering::Relaxed);
            download(&url, &d, None, p, cancel)
        });
        wait_final(&task.progress);
        assert_eq!(task.progress.state(), DownloadState::Cancelled);
        assert!(!dest.exists());
    }

    #[test]
    fn task_reports_done_and_failed() {
        let ok = Task::spawn("ok", |_, _| Ok(()));
        let bad = Task::spawn("bad", |_, _| bail!("boom"));
        wait_final(&ok.progress);
        wait_final(&bad.progress);
        assert_eq!(ok.progress.state(), DownloadState::Done);
        assert_eq!(bad.progress.state(), DownloadState::Failed("boom".into()));
    }

    #[test]
    fn fraction_unknown_total() {
        assert_eq!(Progress::default().fraction(), None);
    }

    fn wait_final(p: &Progress) {
        for _ in 0..500 {
            if !matches!(p.state(), DownloadState::Queued | DownloadState::Downloading) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("task did not finish");
    }
}
