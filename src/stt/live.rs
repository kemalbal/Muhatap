//! Live transcription of a call in progress.
//!
//! A reader thread pulls audio from an [`AudioSource`] about once a second, feeds each channel to its own
//! [`super::segmenter::Segmenter`] and queues finished utterances; a worker thread transcribes them in order and
//! reports [`LiveEvent`]s. Nothing is written to disk.
//!
//! OWNER: stt agent (the trait and types here are shared with the device agent — keep them stable).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};

use super::engine::clean_text;
use super::segmenter::{Segmenter, Utterance};
use super::{SAMPLE_RATE, Speaker, TranscribeError, TranscribeOptions, Transcriber};

/// How long the reader waits for the recording to appear.
const READY_TIMEOUT: Duration = Duration::from_secs(25);
/// Pause after a read that returned no samples (a source that does not block).
const IDLE_POLL: Duration = Duration::from_millis(500);

/// New samples since the previous read (16 kHz s16le mono per channel; either may be empty).
#[derive(Debug, Clone, Default)]
pub struct ChannelChunk {
    pub me: Vec<i16>,
    pub them: Vec<i16>,
}

pub trait AudioSource: Send {
    /// Blocks until audio is available or `timeout`; `Ok(false)` = no recording found.
    fn wait_ready(&mut self, timeout: Duration) -> Result<bool>;
    /// New audio, or `None` when the recording has ended.
    fn read(&mut self) -> Result<Option<ChannelChunk>>;

    /// Seconds of the recording before the first sample [`Self::read`] returns, known once
    /// [`Self::wait_ready`] said yes. A source that skips the backlog of a call joined midway says so here, and the
    /// lines keep their times in the call.
    fn start_secs(&self) -> f64 {
        0.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    /// Human-readable state ("waiting for audio", "no recording found", …) — `ui` translates nothing here.
    Status(String),
    Line {
        speaker: Speaker,
        start_sec: f64,
        text: String,
    },
    Finished,
}

pub struct LiveSession {
    stop: Arc<AtomicBool>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl LiveSession {
    /// Starts the reader and worker threads. `on_event` is called from the worker thread, in order; the last event
    /// is always [`LiveEvent::Finished`].
    pub fn start(
        source: Box<dyn AudioSource>,
        engine: Arc<dyn Transcriber>,
        opts: TranscribeOptions,
        on_event: Box<dyn Fn(LiveEvent) + Send + Sync>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossbeam_channel::unbounded::<(Speaker, Utterance)>();
        let (status_tx, status_rx) = crossbeam_channel::unbounded::<String>();

        let reader = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("stt-live-reader".into())
                .spawn(move || read_loop(source, &stop, &tx, &status_tx))
        };
        let worker = std::thread::Builder::new()
            .name("stt-live-worker".into())
            .spawn(move || work_loop(&rx, &status_rx, engine.as_ref(), &opts, on_event.as_ref()));
        let threads: Vec<_> = [reader, worker]
            .into_iter()
            .filter_map(|h| h.inspect_err(|e| log::error!("live transcription thread failed to start: {e}")).ok())
            .collect();
        Self { stop, threads: Mutex::new(threads) }
    }

    /// Asks the session to stop after flushing what it has; returns immediately.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Whether both threads have ended (the recording ended, or [`stop`](Self::stop) was called and the rest was
    /// flushed). A session that is still transcribing keeps the speech engine busy.
    pub fn is_finished(&self) -> bool {
        self.threads.lock().unwrap_or_else(|p| p.into_inner()).iter().all(JoinHandle::is_finished)
    }

    /// Blocks until both threads have finished (after [`stop`](Self::stop) or the end of the recording).
    pub fn join(&self) {
        let handles = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|p| p.into_inner()));
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Sent by the reader once audio flows; the worker turns it into a status naming the engine.
const STATUS_LISTENING: &str = "\u{0}listening";
/// Status when the speech engine has stopped under the session; the runtime shows its own text and restarts the
/// engine. Utterances keep being tried, so the session continues once the engine is back.
pub const STATUS_ENGINE_STOPPED: &str = "speech engine stopped";

/// Reader thread: audio in, utterances out. Dropping `tx` on return tells the worker to finish.
fn read_loop(
    mut source: Box<dyn AudioSource>,
    stop: &AtomicBool,
    tx: &Sender<(Speaker, Utterance)>,
    status: &Sender<String>,
) {
    let _ = status.send("waiting for audio".into());
    match source.wait_ready(READY_TIMEOUT) {
        Ok(true) => {
            let _ = status.send(STATUS_LISTENING.into());
        }
        Ok(false) => {
            let _ = status.send("no recording found".into());
            return;
        }
        Err(e) => {
            log::warn!("live transcription: waiting for the recording failed: {e:#}");
            let _ = status.send("no recording found".into());
            return;
        }
    }
    let mut me = Segmenter::new(SAMPLE_RATE);
    let mut them = Segmenter::new(SAMPLE_RATE);
    let skipped = source.start_secs();
    let queue = |speaker, utts: Vec<Utterance>| {
        for mut u in utts {
            u.start_sec += skipped;
            let _ = tx.send((speaker, u));
        }
    };
    while !stop.load(Ordering::SeqCst) {
        match source.read() {
            Ok(Some(chunk)) => {
                let idle = chunk.me.is_empty() && chunk.them.is_empty();
                queue(Speaker::Me, me.push(&to_f32(&chunk.me)));
                queue(Speaker::Them, them.push(&to_f32(&chunk.them)));
                if idle {
                    std::thread::sleep(IDLE_POLL);
                }
            }
            Ok(None) => break,
            Err(e) => {
                log::warn!("live transcription: reading audio failed: {e:#}");
                break;
            }
        }
    }
    queue(Speaker::Me, me.finish());
    queue(Speaker::Them, them.finish());
}

/// Worker thread: transcribes utterances in arrival order.
fn work_loop(
    rx: &Receiver<(Speaker, Utterance)>,
    status: &Receiver<String>,
    engine: &dyn Transcriber,
    opts: &TranscribeOptions,
    on_event: &(dyn Fn(LiveEvent) + Send + Sync),
) {
    let show_status = |s: String| {
        if s == STATUS_LISTENING {
            on_event(LiveEvent::Status(format!("live transcription · {}", engine.describe())));
        } else {
            on_event(LiveEvent::Status(s));
        }
    };
    let forward_status = || {
        while let Ok(s) = status.try_recv() {
            show_status(s);
        }
    };
    // Status changes are shown as they happen, not only when the next utterance arrives.
    let mut status_open = true;
    let mut engine_stopped = false;
    loop {
        let (speaker, utt) = if status_open {
            crossbeam_channel::select! {
                recv(status) -> s => {
                    match s {
                        Ok(s) => show_status(s),
                        Err(_) => status_open = false,
                    }
                    continue;
                }
                recv(rx) -> item => match item {
                    Ok(item) => item,
                    Err(_) => break,
                },
            }
        } else {
            match rx.recv() {
                Ok(item) => item,
                Err(_) => break,
            }
        };
        forward_status();
        match engine.transcribe_live(&utt.samples, opts) {
            Ok(segments) => {
                if std::mem::take(&mut engine_stopped) {
                    show_status(STATUS_LISTENING.into());
                }
                let text = clean_text(&segments, opts);
                if !text.is_empty() {
                    on_event(LiveEvent::Line { speaker, start_sec: utt.start_sec, text });
                }
            }
            Err(e) => {
                log::warn!("live transcription: utterance at {:.1} s failed: {e:#}", utt.start_sec);
                if TranscribeError::find(&e).is_some_and(TranscribeError::is_gone) && !engine_stopped {
                    engine_stopped = true;
                    on_event(LiveEvent::Status(STATUS_ENGINE_STOPPED.into()));
                }
            }
        }
    }
    forward_status();
    on_event(LiveEvent::Finished);
}

fn to_f32(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| f32::from(s) / 32768.0).collect()
}

/// Test helper and demo mode: plays a stereo 16 kHz WAV (L = me, R = them) in real time (`speed` = 1.0) or faster.
///
/// Each [`read`](AudioSource::read) returns one second of audio after sleeping `1 / speed` seconds.
pub struct WavAudioSource {
    me: Vec<i16>,
    them: Vec<i16>,
    pos: usize,
    speed: f32,
}

impl WavAudioSource {
    pub fn open(path: &Path, speed: f32) -> Result<Self> {
        let (me, them) = super::postcall::read_wav_channels(path).context("opening demo audio")?;
        Ok(Self { me, them, pos: 0, speed: speed.max(0.01) })
    }
}

impl AudioSource for WavAudioSource {
    fn wait_ready(&mut self, _timeout: Duration) -> Result<bool> {
        Ok(true)
    }

    fn read(&mut self) -> Result<Option<ChannelChunk>> {
        let len = self.me.len().max(self.them.len());
        if self.pos >= len {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_secs_f32(1.0 / self.speed));
        let step = SAMPLE_RATE as usize;
        let slice = |v: &[i16]| v.get(self.pos..(self.pos + step).min(v.len())).unwrap_or_default().to_vec();
        let chunk = ChannelChunk { me: slice(&self.me), them: slice(&self.them) };
        self.pos += step;
        Ok(Some(chunk))
    }
}

#[cfg(test)]
mod tests {
    use super::super::Segment;
    use super::*;

    struct Fake;
    impl Transcriber for Fake {
        fn transcribe(&self, samples: &[f32], _: &TranscribeOptions) -> Result<Vec<Segment>> {
            let text = format!(" {:.1} sn", samples.len() as f32 / 16_000.0);
            Ok(vec![Segment { start: 0.0, end: 1.0, text, no_speech_prob: None, avg_logprob: None }])
        }
        fn describe(&self) -> String {
            "fake".into()
        }
    }

    /// Plays two bursts per channel from memory.
    struct Scripted(WavAudioSource);
    impl AudioSource for Scripted {
        fn wait_ready(&mut self, t: Duration) -> Result<bool> {
            self.0.wait_ready(t)
        }
        fn read(&mut self) -> Result<Option<ChannelChunk>> {
            self.0.read()
        }
    }

    /// Like [`Scripted`], for a call joined this many seconds in.
    struct Joined(WavAudioSource, f64);
    impl AudioSource for Joined {
        fn wait_ready(&mut self, t: Duration) -> Result<bool> {
            self.0.wait_ready(t)
        }
        fn read(&mut self) -> Result<Option<ChannelChunk>> {
            self.0.read()
        }
        fn start_secs(&self) -> f64 {
            self.1
        }
    }

    #[test]
    fn a_joined_calls_lines_keep_their_time_in_the_call() {
        let tone = |i: usize| (8000.0 * (i as f32 * 0.1).sin()) as i16;
        let total = 16_000 * 5;
        let me: Vec<i16> = (0..total).map(|i| if (16_000..40_000).contains(&i) { tone(i) } else { 0 }).collect();
        let src = Joined(WavAudioSource { me, them: vec![0; total], pos: 0, speed: 100.0 }, 1200.0);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let session = LiveSession::start(
            Box::new(src),
            Arc::new(Fake),
            TranscribeOptions { language: "tr".into(), prompt: String::new(), plus_room_counts: false },
            Box::new(move |e| sink.lock().unwrap().push(e)),
        );
        session.join();
        let starts: Vec<f64> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| if let LiveEvent::Line { start_sec, .. } = e { Some(*start_sec) } else { None })
            .collect();
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert!((1200.5..1202.0).contains(&starts[0]), "{starts:?}");
    }

    #[test]
    fn live_session_emits_lines_in_order_then_finished() {
        let tone = |i: usize| (8000.0 * (i as f32 * 0.1).sin()) as i16;
        let total = 16_000 * 9;
        let me: Vec<i16> = (0..total).map(|i| if (16_000..40_000).contains(&i) { tone(i) } else { 0 }).collect();
        let them: Vec<i16> = (0..total).map(|i| if (80_000..110_000).contains(&i) { tone(i) } else { 0 }).collect();
        let src = Scripted(WavAudioSource { me, them, pos: 0, speed: 100.0 });
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let session = LiveSession::start(
            Box::new(src),
            Arc::new(Fake),
            TranscribeOptions { language: "tr".into(), prompt: String::new(), plus_room_counts: false },
            Box::new(move |e| sink.lock().unwrap().push(e)),
        );
        session.join();
        let events = events.lock().unwrap();
        assert_eq!(events.last(), Some(&LiveEvent::Finished));
        let who: Vec<Speaker> = events
            .iter()
            .filter_map(|e| if let LiveEvent::Line { speaker, .. } = e { Some(*speaker) } else { None })
            .collect();
        assert_eq!(who, [Speaker::Me, Speaker::Them]);
    }

    struct Dead;
    impl Transcriber for Dead {
        fn transcribe(&self, _: &[f32], _: &TranscribeOptions) -> Result<Vec<Segment>> {
            Err(TranscribeError::Gone("whisper-server exited".into()).into())
        }
        fn describe(&self) -> String {
            "dead".into()
        }
    }

    #[test]
    fn a_stopped_engine_is_reported_once() {
        let tone = |i: usize| (8000.0 * (i as f32 * 0.1).sin()) as i16;
        let total = 16_000 * 9;
        let me: Vec<i16> = (0..total).map(|i| if (16_000..40_000).contains(&i) { tone(i) } else { 0 }).collect();
        let them: Vec<i16> = (0..total).map(|i| if (80_000..110_000).contains(&i) { tone(i) } else { 0 }).collect();
        let src = Scripted(WavAudioSource { me, them, pos: 0, speed: 100.0 });
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let session = LiveSession::start(
            Box::new(src),
            Arc::new(Dead),
            TranscribeOptions { language: "tr".into(), prompt: String::new(), plus_room_counts: false },
            Box::new(move |e| sink.lock().unwrap().push(e)),
        );
        session.join();
        let events = events.lock().unwrap();
        let stopped = events.iter().filter(|e| **e == LiveEvent::Status(STATUS_ENGINE_STOPPED.into())).count();
        assert_eq!(stopped, 1, "{events:?}");
        assert_eq!(events.last(), Some(&LiveEvent::Finished));
    }

    struct Missing;
    impl AudioSource for Missing {
        fn wait_ready(&mut self, _: Duration) -> Result<bool> {
            Ok(false)
        }
        fn read(&mut self) -> Result<Option<ChannelChunk>> {
            Ok(None)
        }
    }

    #[test]
    fn missing_recording_reports_status_and_finishes() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let session = LiveSession::start(
            Box::new(Missing),
            Arc::new(Fake),
            TranscribeOptions { language: "tr".into(), prompt: String::new(), plus_room_counts: false },
            Box::new(move |e| sink.lock().unwrap().push(e)),
        );
        session.join();
        let events = events.lock().unwrap();
        assert!(events.contains(&LiveEvent::Status("no recording found".into())));
        assert_eq!(events.last(), Some(&LiveEvent::Finished));
    }
}
