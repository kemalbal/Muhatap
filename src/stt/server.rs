//! whisper.cpp `whisper-server` backend.
//!
//! Started as a hidden child process bound to 127.0.0.1 on a free port with the chosen model; requests are
//! `POST /inference` (multipart: `file` = WAV, `language`, `prompt`, `temperature=0`, `temperature_inc=0`,
//! `response_format=verbose_json`; a whole call also sends `max_context=0` and `suppress_nst=true`).
//! The process is killed when [`WhisperServer`] is dropped or [stopped](Transcriber::stop), and by the system when
//! Muhatap ends in any other way ([`crate::end_with_this_process`]).
//!
//! The server's own output (model loading, CUDA set-up, errors) goes to Muhatap's log, and its last lines explain a
//! failed start.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::SAMPLE_RATE;
use super::engine::{Segment, TranscribeError, TranscribeOptions, Transcriber, normalize, wav_bytes};
use crate::config::UiLanguage;

/// How long [`WhisperServer::start`] waits for the model to load.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// Time limit of a live utterance or a short piece.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
/// A whole call: this much, plus [`CALL_SECS_PER_AUDIO_SEC_GPU`] / `_CPU` seconds per second of audio.
const CALL_TIMEOUT_BASE: Duration = Duration::from_secs(120);
/// Measured: 20.9 minutes of calls in 59 s on an RTX 3070 (large-v3-turbo); a CPU is up to ~10 times slower than
/// real time with the large models. Generous, because a timed-out call is transcribed again from the start.
const CALL_SECS_PER_AUDIO_SEC_GPU: f64 = 1.0;
const CALL_SECS_PER_AUDIO_SEC_CPU: f64 = 12.0;
/// Lines of the server's output kept for error messages.
const OUTPUT_TAIL_LINES: usize = 40;
/// Windows `STATUS_DLL_NOT_FOUND`: the executable cannot load (missing CUDA runtime, wrong build for the PC).
const STATUS_DLL_NOT_FOUND: u32 = 0xC000_0135;

/// Why the engine did not start. The English text is for the log; [`StartError::text`] is for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    ExeMissing(PathBuf),
    ModelMissing(PathBuf),
    Spawn(String),
    /// The process ended before it answered; `output` holds its last lines.
    Exited {
        status: String,
        missing_dll: bool,
        output: String,
    },
    NotReady {
        secs: u64,
        output: String,
    },
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExeMissing(p) => write!(f, "whisper-server not found at {}", p.display()),
            Self::ModelMissing(p) => write!(f, "whisper model not found at {}", p.display()),
            Self::Spawn(e) => write!(f, "starting whisper-server: {e}"),
            Self::Exited { status, output, .. } => {
                write!(f, "whisper-server exited during start-up ({status}){}", suffix(output))
            }
            Self::NotReady { secs, output } => {
                write!(f, "whisper-server did not become ready within {secs} s{}", suffix(output))
            }
        }
    }
}

impl std::error::Error for StartError {}

impl StartError {
    /// Plain-language reason in the interface language, shown after "Speech engine failed:"; the details stay in
    /// the log.
    pub fn text(&self, lang: UiLanguage) -> String {
        let tr = lang == UiLanguage::Tr;
        let s = match self {
            Self::ExeMissing(_) | Self::ModelMissing(_) if tr => {
                "bir dosyası bulunamadı; motoru Ayarlar'dan yeniden kurun"
            }
            Self::ExeMissing(_) | Self::ModelMissing(_) => {
                "one of its files is missing; reinstall the engine from Settings"
            }
            Self::Exited { missing_dll: true, .. } if tr => {
                "bir parçası eksik ya da bu bilgisayara uymuyor; Ayarlar'dan işlemci (CPU) sürümünü kurun"
            }
            Self::Exited { missing_dll: true, .. } => {
                "part of it is missing or does not suit this computer; install the processor (CPU) version from \
                 Settings"
            }
            Self::Spawn(_) | Self::Exited { .. } if tr => "açılırken kapandı (ayrıntı günlükte)",
            Self::Spawn(_) | Self::Exited { .. } => "it closed while starting (details in the log)",
            Self::NotReady { secs, .. } if tr => return format!("{secs} sn içinde hazır olmadı"),
            Self::NotReady { secs, .. } => return format!("it was not ready within {secs} s"),
        };
        s.to_string()
    }
}

pub struct WhisperServer {
    child: Mutex<Child>,
    base_url: String,
    description: String,
    gpu: bool,
    agent: ureq::Agent,
    /// whisper-server handles one request at a time; queueing here keeps timeouts meaningful.
    request: Mutex<()>,
    /// Live utterances waiting for [`Self::request`]; whole-call and other requests let them go first.
    live_waiting: AtomicUsize,
    /// Last lines the server printed.
    output: Arc<Mutex<VecDeque<String>>>,
}

/// What a request is for: decides its parameters, time limit and priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Live,
    Piece,
    Call,
}

impl WhisperServer {
    /// Starts `engine_dir/whisper-server(.exe)` with `model`. `gpu = false` passes `--no-gpu`.
    /// Waits until the server answers (up to 60 s; model loading takes a few seconds). The error is a
    /// [`StartError`].
    pub fn start(engine_dir: &Path, model: &Path, gpu: bool) -> Result<Self> {
        let exe = engine_dir.join(if cfg!(windows) { "whisper-server.exe" } else { "whisper-server" });
        if !exe.is_file() {
            return Err(StartError::ExeMissing(exe).into());
        }
        if !model.is_file() {
            return Err(StartError::ModelMissing(model.to_path_buf()).into());
        }
        let port = free_port().map_err(|e| StartError::Spawn(format!("finding a free local port: {e}")))?;
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));

        let mut cmd = Command::new(&exe);
        cmd.arg("-m")
            .arg(model)
            .args(["--host", "127.0.0.1", "--port", &port.to_string(), "-l", "tr", "-t", &threads.to_string()])
            // No temperature fallback: it produces garbage text in other languages.
            .arg("-nf");
        if !gpu {
            cmd.arg("-ng");
        }
        cmd.current_dir(engine_dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        crate::hide_console(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| StartError::Spawn(format!("{}: {e}", exe.display())))?;
        // `Drop` below covers an orderly shutdown; this covers every other way Muhatap can end. Without it a crash
        // or a killed app leaves a server holding the model in memory (seen in testing: nine left over in one day).
        if !crate::end_with_this_process(&child) && cfg!(windows) {
            log::warn!("whisper-server is not tied to Muhatap; it may outlive a crash");
        }
        let output = Arc::new(Mutex::new(VecDeque::with_capacity(OUTPUT_TAIL_LINES)));
        // The pipes must be read all the time, or the server blocks once a pipe buffer is full.
        forward_output(child.stdout.take(), &output);
        forward_output(child.stderr.take(), &output);

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .into();
        let base_url = format!("http://127.0.0.1:{port}");
        if let Err(e) = wait_healthy(&agent, &base_url, &mut child, &output) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.into());
        }

        let model_name = model.file_stem().map_or_else(|| "model".into(), |s| s.to_string_lossy().into_owned());
        let model_name = model_name.strip_prefix("ggml-").unwrap_or(&model_name).to_owned();
        let description = format!("{model_name} · {}", if gpu { "GPU" } else { "CPU" });
        Ok(Self {
            child: Mutex::new(child),
            base_url,
            description,
            gpu,
            agent,
            request: Mutex::new(()),
            live_waiting: AtomicUsize::new(0),
            output,
        })
    }

    /// Waits for the server. Live utterances go before anything else that is waiting.
    fn turn(&self, purpose: Purpose) -> MutexGuard<'_, ()> {
        let take = || self.request.lock().unwrap_or_else(|p| p.into_inner());
        if purpose == Purpose::Live {
            self.live_waiting.fetch_add(1, Ordering::SeqCst);
            let guard = take();
            self.live_waiting.fetch_sub(1, Ordering::SeqCst);
            return guard;
        }
        loop {
            while self.live_waiting.load(Ordering::SeqCst) > 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            let guard = take();
            if self.live_waiting.load(Ordering::SeqCst) == 0 {
                return guard;
            }
        }
    }

    /// Whether the server process still runs.
    fn running(&self) -> bool {
        matches!(self.child.lock().unwrap_or_else(|p| p.into_inner()).try_wait(), Ok(None))
    }

    /// Whether the server still runs and answers `/health`.
    fn healthy(&self) -> bool {
        self.running()
            && self
                .agent
                .get(&format!("{}/health", self.base_url))
                .config()
                .timeout_global(Some(Duration::from_secs(3)))
                .build()
                .call()
                .is_ok_and(|r| r.status().is_success())
    }

    /// A failed request: [`TranscribeError::Gone`] when the server is not there any more, otherwise `Request`.
    fn transport_error(&self, what: &str, e: &ureq::Error) -> TranscribeError {
        if self.healthy() {
            TranscribeError::Request(format!("{what}: {e}"))
        } else {
            TranscribeError::Gone(format!("{what}: {e}{}", suffix(&self.last_output())))
        }
    }

    fn last_output(&self) -> String {
        tail_text(&self.output.lock().unwrap_or_else(|p| p.into_inner()), 3)
    }

    fn infer(&self, samples: &[f32], opts: &TranscribeOptions, purpose: Purpose) -> Result<Vec<Segment>> {
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        let wav = wav_bytes(&normalize(samples), SAMPLE_RATE);
        let boundary = format!("----muhatap{:016x}", rand::random::<u64>());
        let body = multipart(&boundary, &wav, &request_fields(opts, purpose));
        let audio_secs = samples.len() as f64 / f64::from(SAMPLE_RATE);
        let timeout = if purpose == Purpose::Call { call_timeout(audio_secs, self.gpu) } else { REQUEST_TIMEOUT };

        let _turn = self.turn(purpose);
        if !self.running() {
            let why = format!("whisper-server is not running{}", suffix(&self.last_output()));
            return Err(TranscribeError::Gone(why).into());
        }
        let sent = self
            .agent
            .post(&format!("{}/inference", self.base_url))
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
            .send(&body[..]);
        let mut response = sent.map_err(|e| self.transport_error("posting audio to whisper-server", &e))?;
        let status = response.status();
        let text = response
            .body_mut()
            .with_config()
            .limit(64 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| self.transport_error("reading whisper-server's answer", &e))?;
        if !status.is_success() {
            let detail: String = text.chars().take(200).collect();
            return Err(TranscribeError::Response(format!("whisper-server returned {status}: {detail}")).into());
        }
        let json: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| TranscribeError::Response(format!("parsing whisper-server's answer: {e}")))?;
        parse_response(&json).map_err(|e| TranscribeError::Response(format!("{e:#}")).into())
    }
}

/// Form fields of an `/inference` request. Temperature 0 without fallback for everything; a whole call also gets
/// no previous-text context (`max_context=0`, the `-mc 0` the owner measured; it also disables the prompt, which
/// measured no better) and suppressed non-speech tokens (`-sns`).
fn request_fields(opts: &TranscribeOptions, purpose: Purpose) -> Vec<(&'static str, &str)> {
    let mut fields = vec![
        ("language", opts.language.as_str()),
        ("temperature", "0.0"),
        ("temperature_inc", "0.0"),
        ("response_format", "verbose_json"),
        ("prompt", opts.prompt.as_str()),
    ];
    if purpose == Purpose::Call {
        fields.push(("max_context", "0"));
        fields.push(("suppress_nst", "true"));
    }
    fields
}

/// Time limit for transcribing `audio_secs` of a whole call.
fn call_timeout(audio_secs: f64, gpu: bool) -> Duration {
    let per_sec = if gpu { CALL_SECS_PER_AUDIO_SEC_GPU } else { CALL_SECS_PER_AUDIO_SEC_CPU };
    CALL_TIMEOUT_BASE + Duration::from_secs_f64(audio_secs.max(0.0) * per_sec)
}

/// `": text"`, or nothing for an empty text.
fn suffix(text: &str) -> String {
    if text.is_empty() { String::new() } else { format!(": {text}") }
}

/// The last `n` lines, joined.
fn tail_text(lines: &VecDeque<String>, n: usize) -> String {
    let skip = lines.len().saturating_sub(n);
    lines.iter().skip(skip).map(String::as_str).collect::<Vec<_>>().join(" | ")
}

/// Reads one of the server's pipes line by line into the log and the tail buffer, until the pipe closes.
fn forward_output<R: Read + Send + 'static>(pipe: Option<R>, tail: &Arc<Mutex<VecDeque<String>>>) {
    let Some(pipe) = pipe else { return };
    let tail = Arc::clone(tail);
    let spawned = std::thread::Builder::new().name("whisper-server-output".into()).spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&raw).trim().to_string();
            if line.is_empty() {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            if lower.contains("error") || lower.contains("failed") || lower.contains("out of memory") {
                log::warn!("whisper-server: {line}");
            } else {
                log::debug!("whisper-server: {line}");
            }
            let mut t = tail.lock().unwrap_or_else(|p| p.into_inner());
            if t.len() == OUTPUT_TAIL_LINES {
                t.pop_front();
            }
            t.push_back(line);
        }
    });
    if let Err(e) = spawned {
        log::warn!("cannot read whisper-server's output: {e}");
    }
}

/// Asks the OS for an unused port by binding port 0 and reading it back.
fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn exited(status: ExitStatus, output: &Arc<Mutex<VecDeque<String>>>) -> StartError {
    // The reader threads need a moment to collect the last lines after the process ended.
    std::thread::sleep(Duration::from_millis(200));
    let missing_dll = status.code().is_some_and(|c| c as u32 == STATUS_DLL_NOT_FOUND);
    let output = tail_text(&output.lock().unwrap_or_else(|p| p.into_inner()), 3);
    StartError::Exited { status: status.to_string(), missing_dll, output }
}

fn wait_healthy(
    agent: &ureq::Agent,
    base_url: &str,
    child: &mut Child,
    output: &Arc<Mutex<VecDeque<String>>>,
) -> Result<(), StartError> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Err(exited(status, output)),
            Ok(None) => {}
            Err(e) => return Err(StartError::Spawn(format!("checking whisper-server: {e}"))),
        }
        let ready = agent
            .get(&format!("{base_url}/health"))
            .call()
            .ok()
            .and_then(|mut r| r.body_mut().read_json::<serde_json::Value>().ok())
            .is_some_and(|v| v["status"] == "ok");
        if ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let output = tail_text(&output.lock().unwrap_or_else(|p| p.into_inner()), 3);
            return Err(StartError::NotReady { secs: START_TIMEOUT.as_secs(), output });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Builds a `multipart/form-data` body with one file part (`file`) and the given text fields.
fn multipart(boundary: &str, wav: &[u8], fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav.len() + 1024);
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Parses a `verbose_json` inference response into segments.
fn parse_response(json: &serde_json::Value) -> Result<Vec<Segment>> {
    if let Some(err) = json.get("error") {
        anyhow::bail!("whisper-server error: {err}");
    }
    let num = |v: &serde_json::Value, key: &str| v.get(key).and_then(serde_json::Value::as_f64);
    let segments = json.get("segments").and_then(|s| s.as_array());
    let Some(segments) = segments else {
        // Plain `json` format: only the whole text.
        let text = json.get("text").and_then(|t| t.as_str()).context("response has neither segments nor text")?;
        let end = num(json, "duration").unwrap_or(0.0);
        return Ok(vec![Segment { start: 0.0, end, text: text.to_owned(), no_speech_prob: None, avg_logprob: None }]);
    };
    Ok(segments
        .iter()
        .map(|s| Segment {
            start: num(s, "start").unwrap_or(0.0),
            end: num(s, "end").unwrap_or(0.0),
            text: s.get("text").and_then(|t| t.as_str()).unwrap_or_default().to_owned(),
            no_speech_prob: num(s, "no_speech_prob").map(|v| v as f32),
            avg_logprob: num(s, "avg_logprob").map(|v| v as f32),
        })
        .collect())
}

impl Transcriber for WhisperServer {
    fn transcribe(&self, samples: &[f32], opts: &TranscribeOptions) -> Result<Vec<Segment>> {
        self.infer(samples, opts, Purpose::Piece)
    }

    fn transcribe_live(&self, samples: &[f32], opts: &TranscribeOptions) -> Result<Vec<Segment>> {
        self.infer(samples, opts, Purpose::Live)
    }

    fn transcribe_call(&self, samples: &[f32], opts: &TranscribeOptions) -> Result<Vec<Segment>> {
        self.infer(samples, opts, Purpose::Call)
    }

    /// The process runs and answers `/health` within 3 s: a server that hangs counts as stopped too.
    fn is_alive(&self) -> bool {
        self.healthy()
    }

    fn stop(&self) {
        let mut child = self.child.lock().unwrap_or_else(|p| p.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }

    fn describe(&self) -> String {
        self.description.clone()
    }
}

impl Drop for WhisperServer {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|p| p.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_layout() {
        let body = multipart("B", b"RIFF", &[("language", "tr")]);
        let s = String::from_utf8_lossy(&body);
        assert!(s.starts_with("--B\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\ntr\r\n--B\r\n"));
        assert!(s.contains("name=\"file\"; filename=\"audio.wav\""));
        assert!(s.ends_with("RIFF\r\n--B--\r\n"));
    }

    #[test]
    fn parses_verbose_json() {
        let v = serde_json::json!({"text": " Merhaba", "language": "turkish", "duration": 2.0, "segments": [
            {"text": " Merhaba", "start": 0.0, "end": 1.5, "avg_logprob": -0.25, "no_speech_prob": 0.01}]});
        let segs = parse_response(&v).unwrap();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, " Merhaba");
        assert_eq!(segs[0].avg_logprob, Some(-0.25));
        assert!(parse_response(&serde_json::json!({"error": "boom"})).is_err());
    }

    #[test]
    fn a_whole_call_has_no_context_and_no_fallback() {
        let opts = TranscribeOptions { language: "tr".into(), prompt: "Alo".into(), plus_room_counts: false };
        let call = request_fields(&opts, Purpose::Call);
        for field in [("max_context", "0"), ("temperature", "0.0"), ("temperature_inc", "0.0"), ("language", "tr")] {
            assert!(call.contains(&field), "{field:?}");
        }
        let live = request_fields(&opts, Purpose::Live);
        assert!(!live.iter().any(|(k, _)| *k == "max_context"));
        assert!(live.contains(&("temperature_inc", "0.0")));
    }

    #[test]
    fn call_timeout_grows_with_the_audio() {
        assert_eq!(call_timeout(0.0, true), CALL_TIMEOUT_BASE);
        assert!(call_timeout(600.0, true) > Duration::from_secs(700));
        assert!(call_timeout(600.0, false) > Duration::from_secs(7000));
    }

    #[test]
    fn keeps_the_last_output_lines() {
        let lines: VecDeque<String> = ["a", "b", "c", "d"].into_iter().map(String::from).collect();
        assert_eq!(tail_text(&lines, 2), "c | d");
        assert_eq!(tail_text(&VecDeque::new(), 3), "");
    }

    #[test]
    fn start_errors_read_well_in_both_languages() {
        let dll =
            StartError::Exited { status: "exit code: 0xc0000135".into(), missing_dll: true, output: String::new() };
        assert!(dll.text(UiLanguage::Tr).contains("işlemci"));
        assert!(dll.text(UiLanguage::En).contains("processor"));
        let slow = StartError::NotReady { secs: 60, output: "loading".into() };
        assert_eq!(slow.text(UiLanguage::Tr), "60 sn içinde hazır olmadı");
        assert!(slow.to_string().contains("loading"), "the log keeps the server's last line");
    }

    #[test]
    fn missing_files_are_start_errors() {
        let dir = tempfile::tempdir().unwrap();
        let err = WhisperServer::start(dir.path(), &dir.path().join("model.bin"), true).err().unwrap();
        assert!(matches!(err.downcast_ref::<StartError>(), Some(StartError::ExeMissing(_))));
    }
}
