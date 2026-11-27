//! Transcription of a finished recording (stereo WAV, L = me, R = them).
//!
//! The method the owner measured on 20 real calls (wiki, 26.11.2026; reference scripts `hibrit.py` and
//! `deneme.py`): transcribing each channel in short pieces made Whisper invent text and lose whole sides, so a
//! stereo call is
//! 1. mixed into one mono stream,
//! 2. shortened: every pause longer than 0.3 s (both channels quiet) is cut to 0.3 s, keeping a map back to the
//!    original times ([`Squeezed`]),
//! 3. transcribed as a whole ([`Transcriber::transcribe_call`]: temperature 0, no fallback, no previous-text
//!    context), in windows of at most a minute cut in pauses ([`Squeezed::windows`]): one request holds the speech
//!    engine until it returns, so a whole call in one request (minutes on a CPU) kept the next call's live lines
//!    waiting; without previous-text context nothing is lost between windows,
//! 4. split between the speakers by the clean channels: a segment whose speech frames are at least 75 % one
//!    channel's goes to that speaker whole; otherwise its words are spread over its speech frames by length and
//!    each word goes to the channel that speaks there ([`assign_segment`]),
//! 5. mapped back to the call's own times.
//!
//! A mono recording (the recorder's single-channel fallback) has no speaker information; it keeps the older
//! per-utterance path and its lines carry a neutral speaker.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::engine::clean_text;
use super::segmenter::segment_all;
use super::{SAMPLE_RATE, Segment, Speaker, TranscribeOptions, Transcriber};

/// How long a summary command may run.
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(180);
/// Analysis frame: 20 ms at 16 kHz.
const FRAME: usize = 320;
/// A pause is cut to this many frames (0.3 s).
const PAUSE_KEPT_FRAMES: usize = 15;
/// Speech is widened by this many frames (0.2 s) on both sides before pauses are cut, so word edges stay.
const SPEECH_PAD_FRAMES: usize = 10;
/// The mix (L + R) is speech above this level (dBFS, frame RMS).
const SILENCE_DB: f64 = -45.0;
/// A frame belongs to a channel that is above this level and [`OWNER_MARGIN_DB`] louder than the other one.
const SPEECH_DB: f64 = -42.0;
const OWNER_MARGIN_DB: f64 = 6.0;
/// A segment whose owned speech frames are at least this share one channel's goes to that speaker whole.
const SOLE_SHARE: f64 = 0.75;
/// Consecutive pieces of one speaker that start within this many seconds of the line's start join that line.
const LINE_JOIN_SECS: f64 = 8.0;
/// Longest window of the shortened call sent in one request (60 s of 20 ms frames): a live utterance of the next
/// call waits for at most one window.
const WINDOW_FRAMES: usize = 60 * 50;
/// A window ends in the longest pause of its last this many frames (20 s), so no word is cut in two.
const WINDOW_CUT_FRAMES: usize = WINDOW_FRAMES / 3;
/// Without a pause there (steady background noise keeps every frame above [`SILENCE_DB`]), it ends in the middle of
/// the quietest this many frames (0.1 s): the gap between two words, rather than a stop inside one.
const DIP_FRAMES: usize = 5;
/// The recorder's single-channel fallback records at 48 kHz when 16 kHz is refused.
const FALLBACK_RATE: u32 = 48_000;

/// Who said a transcript line. A mono recording holds both sides in one channel, so its lines are [`Neutral`].
///
/// [`Neutral`]: TranscriptSpeaker::Neutral
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptSpeaker {
    Me,
    Them,
    Neutral,
}

impl From<Speaker> for TranscriptSpeaker {
    fn from(value: Speaker) -> Self {
        match value {
            Speaker::Me => Self::Me,
            Speaker::Them => Self::Them,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptLine {
    pub speaker: TranscriptSpeaker,
    pub start_sec: f64,
    pub text: String,
}

/// A recording as 16 kHz samples. Stereo is L = me, R = them; mono keeps everything in `them`.
struct WavChannels {
    me: Vec<i16>,
    them: Vec<i16>,
    mono: bool,
}

fn read_wav(path: &Path) -> Result<WavChannels> {
    let mut reader = hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let spec = reader.spec();
    if !matches!(spec.sample_rate, SAMPLE_RATE | FALLBACK_RATE)
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        bail!(
            "{}: expected 16 or 48 kHz 16-bit PCM, got {} Hz {}-bit {:?}",
            path.display(),
            spec.sample_rate,
            spec.bits_per_sample,
            spec.sample_format
        );
    }
    let samples = reader.samples::<i16>().collect::<Result<Vec<_>, _>>().context("reading WAV samples")?;
    let (mut me, mut them, mono) = match spec.channels {
        1 => (Vec::new(), samples, true),
        2 => {
            let left = samples.iter().step_by(2).copied().collect();
            (left, samples.iter().skip(1).step_by(2).copied().collect(), false)
        }
        n => bail!("{}: expected 1 or 2 channels, got {n}", path.display()),
    };
    if spec.sample_rate == FALLBACK_RATE {
        me = resample_48k_to_16k(&me);
        them = resample_48k_to_16k(&them);
    }
    Ok(WavChannels { me, them, mono })
}

/// Reads a 16-bit PCM WAV (16 kHz, or the recorder's 48 kHz fallback, which is resampled) as 16 kHz
/// `(me, them)` samples: stereo is L = me, R = them; a mono file is returned as `them` with `me` empty.
pub fn read_wav_channels(path: &Path) -> Result<(Vec<i16>, Vec<i16>)> {
    let wav = read_wav(path)?;
    Ok((wav.me, wav.them))
}

/// Like [`read_wav_channels`], scaled to [-1, 1].
pub fn read_channels(path: &Path) -> Result<(Vec<f32>, Vec<f32>)> {
    let (me, them) = read_wav_channels(path)?;
    Ok((to_f32(&me), to_f32(&them)))
}

fn to_f32(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| f32::from(s) / 32768.0).collect()
}

/// Transcribes a finished recording (see the module comment). Engine failures carry a
/// [`super::TranscribeError`]; an unreadable file does not.
///
/// `between` runs before every request. A request holds the speech engine until it returns, so the caller waits
/// there while the next call is transcribed live: that call's lines then wait for at most one window once, not for
/// every remaining window of this one. It returns `false` to stop (the core shuts down), which fails this
/// transcription.
pub fn transcribe_wav(
    path: &Path,
    engine: &dyn Transcriber,
    opts: &TranscribeOptions,
    between: &mut dyn FnMut() -> bool,
) -> Result<Vec<TranscriptLine>> {
    let wav = read_wav(path)?;
    if wav.mono {
        return transcribe_pieces(&to_f32(&wav.them), TranscriptSpeaker::Neutral, engine, opts, between);
    }
    let squeezed = Squeezed::new(&wav.me, &wav.them);
    drop(wav);
    if squeezed.mix.is_empty() {
        return Ok(Vec::new());
    }
    let mut segments = Vec::new();
    for (a, b) in squeezed.windows() {
        // A window of nothing but quiet gets no request (Whisper invents text on silence).
        if !(a..b).any(|k| squeezed.speech[squeezed.keep[k]]) {
            continue;
        }
        let offset = (a * FRAME) as f64 / f64::from(SAMPLE_RATE);
        if !between() {
            bail!("stopped before the window at {:.1} s of the call", squeezed.original_secs(offset));
        }
        let part =
            engine.transcribe_call(&squeezed.mix[a * FRAME..b * FRAME], opts).context("transcribing the call")?;
        segments.extend(part.into_iter().map(|s| Segment { start: s.start + offset, end: s.end + offset, ..s }));
    }
    Ok(lines_from_segments(&segments, &squeezed, opts))
}

/// The older path: the channel is cut into utterances and each is transcribed on its own.
fn transcribe_pieces(
    samples: &[f32],
    speaker: TranscriptSpeaker,
    engine: &dyn Transcriber,
    opts: &TranscribeOptions,
    between: &mut dyn FnMut() -> bool,
) -> Result<Vec<TranscriptLine>> {
    let mut lines = Vec::new();
    for utt in segment_all(samples, SAMPLE_RATE) {
        if !between() {
            bail!("stopped before the utterance at {:.1} s", utt.start_sec);
        }
        let segments = engine
            .transcribe(&utt.samples, opts)
            .with_context(|| format!("transcribing the utterance at {:.1} s", utt.start_sec))?;
        let text = clean_text(&segments, opts);
        if !text.is_empty() {
            lines.push(TranscriptLine { speaker, start_sec: utt.start_sec, text });
        }
    }
    Ok(lines)
}

/// Low-pass filters (63-tap windowed sinc, 7 kHz) and keeps every third sample, so the 48 kHz fallback does not
/// alias into the 16 kHz band Whisper hears.
fn resample_48k_to_16k(input: &[i16]) -> Vec<i16> {
    const TAPS: usize = 63;
    const CUTOFF: f64 = 7_000.0 / 48_000.0;
    if input.is_empty() {
        return Vec::new();
    }
    let mid = (TAPS / 2) as isize;
    let mut kernel = [0.0_f64; TAPS];
    for (i, k) in kernel.iter_mut().enumerate() {
        let x = (i as isize - mid) as f64;
        let sinc = if x == 0.0 {
            2.0 * CUTOFF
        } else {
            (2.0 * std::f64::consts::PI * CUTOFF * x).sin() / (std::f64::consts::PI * x)
        };
        let window = 0.54 - 0.46 * (2.0 * std::f64::consts::PI * i as f64 / (TAPS - 1) as f64).cos();
        *k = sinc * window;
    }
    let sum: f64 = kernel.iter().sum();
    let last = input.len() as isize - 1;
    (0..input.len())
        .step_by(3)
        .map(|at| {
            let filtered: f64 = kernel
                .iter()
                .enumerate()
                .map(|(i, k)| f64::from(input[(at as isize + i as isize - mid).clamp(0, last) as usize]) * k)
                .sum();
            (filtered / sum).round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
        })
        .collect()
}

/// One 20 ms frame of the original call.
#[derive(Debug, Clone, Copy, Default)]
struct Frame {
    /// Sum of squares of each channel's samples (scaled to [-1, 1]).
    me: f64,
    them: f64,
    /// Sum of squares of the mix (L + R).
    mix: f64,
    /// The channel that speaks in this frame, if one clearly does.
    owner: Option<TranscriptSpeaker>,
}

/// The call with its long pauses cut short, and the way back to the original times.
struct Squeezed {
    /// Mono mix of the kept frames, scaled to [-1, 1]; empty when the call holds no speech at all.
    mix: Vec<f32>,
    /// Original frame index of each kept frame.
    keep: Vec<usize>,
    /// Every frame of the original call.
    frames: Vec<Frame>,
    /// Whether each frame of the original call holds sound (the mix above [`SILENCE_DB`]).
    speech: Vec<bool>,
}

/// Level of a frame in dBFS from its sum of squares.
fn level_db(sum_sq: f64) -> f64 {
    20.0 * ((sum_sq / FRAME as f64).sqrt() + 1e-9).log10()
}

impl Squeezed {
    fn new(me: &[i16], them: &[i16]) -> Self {
        let len = me.len().max(them.len());
        let n = len.div_ceil(FRAME);
        let at = |c: &[i16], i: usize| c.get(i).map_or(0.0, |&s| f64::from(s) / 32768.0);
        let mut frames = Vec::with_capacity(n);
        let mut speech = Vec::with_capacity(n);
        for f in 0..n {
            let (mut l2, mut r2, mut m2) = (0.0, 0.0, 0.0);
            for i in f * FRAME..(f + 1) * FRAME {
                let (l, r) = (at(me, i), at(them, i));
                l2 += l * l;
                r2 += r * r;
                m2 += (l + r) * (l + r);
            }
            speech.push(level_db(m2) > SILENCE_DB);
            let (dl, dr) = (level_db(l2), level_db(r2));
            let owner = if dl > SPEECH_DB && dl >= dr + OWNER_MARGIN_DB {
                Some(TranscriptSpeaker::Me)
            } else if dr > SPEECH_DB && dr >= dl + OWNER_MARGIN_DB {
                Some(TranscriptSpeaker::Them)
            } else {
                None
            };
            frames.push(Frame { me: l2, them: r2, mix: m2, owner });
        }
        let keep = kept_frames(&speech);
        let mut mix = Vec::new();
        // Nothing but quiet: no request at all (Whisper invents text on silence).
        if keep.iter().any(|&f| speech[f]) {
            mix.reserve(keep.len() * FRAME);
            for &f in &keep {
                for i in f * FRAME..(f + 1) * FRAME {
                    mix.push(((at(me, i) + at(them, i)) * 0.5) as f32);
                }
            }
        }
        Self { mix, keep, frames, speech }
    }

    /// Kept-frame ranges `[a, b)` that cover the shortened stream in order, at most [`WINDOW_FRAMES`] each. Each one
    /// but the last ends in the middle of the longest quiet stretch of its last [`WINDOW_CUT_FRAMES`] frames, or of
    /// their quietest [`DIP_FRAMES`] when none is quiet.
    fn windows(&self) -> Vec<(usize, usize)> {
        let n = self.keep.len();
        let quiet = |k: usize| !self.speech[self.keep[k]];
        let mut out = Vec::new();
        let mut a = 0;
        while a < n {
            let mut b = (a + WINDOW_FRAMES).min(n);
            if b < n {
                let (mut best, mut best_len, mut run) = (None, 0, 0);
                for k in b - WINDOW_CUT_FRAMES..b {
                    run = if quiet(k) { run + 1 } else { 0 };
                    if run > best_len {
                        best_len = run;
                        best = Some(k + 1 - run + run / 2);
                    }
                }
                b = best.unwrap_or_else(|| self.quietest(b - WINDOW_CUT_FRAMES, b));
            }
            out.push((a, b));
            a = b;
        }
        out
    }

    /// The kept frame in the middle of the [`DIP_FRAMES`] kept frames of `[from, to)` with the least mix energy.
    fn quietest(&self, from: usize, to: usize) -> usize {
        let energy = |k: usize| self.frames[self.keep[k]].mix;
        (from..=to.saturating_sub(DIP_FRAMES).max(from))
            .map(|s| (s, (s..(s + DIP_FRAMES).min(to)).map(energy).sum::<f64>()))
            .min_by(|x, y| x.1.total_cmp(&y.1))
            .map_or(to, |(s, _)| (s + DIP_FRAMES / 2).min(to - 1))
    }

    /// Original call time of a time in the shortened stream.
    fn original_secs(&self, squeezed_secs: f64) -> f64 {
        let Some(&last) = self.keep.last() else { return 0.0 };
        let sample = (squeezed_secs.max(0.0) * f64::from(SAMPLE_RATE)) as usize;
        let (frame, within) = match self.keep.get(sample / FRAME) {
            Some(&f) => (f, sample % FRAME),
            None => (last, FRAME),
        };
        (frame * FRAME + within) as f64 / f64::from(SAMPLE_RATE)
    }

    /// Kept-frame index range `[a, b)` of a time span of the shortened stream; never empty while frames exist.
    fn span(&self, start: f64, end: f64) -> (usize, usize) {
        let frame_of = |t: f64| (t.max(0.0) * f64::from(SAMPLE_RATE)) as usize / FRAME;
        let a = frame_of(start).min(self.keep.len().saturating_sub(1));
        let b = frame_of(end).clamp(a + 1, self.keep.len().max(a + 1));
        (a, b)
    }
}

/// Indices of the frames that stay: speech (widened by [`SPEECH_PAD_FRAMES`]) and the first
/// [`PAUSE_KEPT_FRAMES`] frames of every pause.
fn kept_frames(speech: &[bool]) -> Vec<usize> {
    let n = speech.len();
    let mut wide = vec![false; n];
    for (i, _) in speech.iter().enumerate().filter(|(_, s)| **s) {
        for w in &mut wide[i.saturating_sub(SPEECH_PAD_FRAMES)..(i + SPEECH_PAD_FRAMES + 1).min(n)] {
            *w = true;
        }
    }
    let mut keep = Vec::with_capacity(n);
    let mut pause = 0;
    for (i, w) in wide.into_iter().enumerate() {
        if w {
            pause = 0;
            keep.push(i);
        } else {
            pause += 1;
            if pause <= PAUSE_KEPT_FRAMES {
                keep.push(i);
            }
        }
    }
    keep
}

/// Transcript lines from the segments of the shortened call: speakers assigned, times mapped back, and consecutive
/// pieces of one speaker joined while they start within [`LINE_JOIN_SECS`] of the line.
fn lines_from_segments(segments: &[Segment], squeezed: &Squeezed, opts: &TranscribeOptions) -> Vec<TranscriptLine> {
    let mut lines: Vec<TranscriptLine> = Vec::new();
    for segment in segments {
        for (speaker, at, text) in assign_segment(segment, squeezed, opts) {
            let start_sec = squeezed.original_secs(at);
            match lines.last_mut() {
                Some(line) if line.speaker == speaker && start_sec - line.start_sec < LINE_JOIN_SECS => {
                    line.text.push(' ');
                    line.text.push_str(&text);
                }
                _ => lines.push(TranscriptLine { speaker, start_sec, text }),
            }
        }
    }
    lines
}

/// Splits one segment between the speakers: `(speaker, time in the shortened stream, text)` pieces in order.
fn assign_segment(
    segment: &Segment,
    squeezed: &Squeezed,
    opts: &TranscribeOptions,
) -> Vec<(TranscriptSpeaker, f64, String)> {
    let text = clean_text(std::slice::from_ref(segment), opts);
    if text.is_empty() || squeezed.keep.is_empty() {
        return Vec::new();
    }
    let (a, b) = squeezed.span(segment.start, segment.end);
    let frames: Vec<(usize, Frame)> = (a..b).map(|k| (k, squeezed.frames[squeezed.keep[k]])).collect();
    let count = |who| frames.iter().filter(|(_, f)| f.owner == Some(who)).count();
    let (mine, theirs) = (count(TranscriptSpeaker::Me), count(TranscriptSpeaker::Them));
    let majority = if mine + theirs > 0 {
        if mine >= theirs { TranscriptSpeaker::Me } else { TranscriptSpeaker::Them }
    } else {
        // No frame clearly belongs to one side (both quiet, or both at once): the louder channel takes it.
        let (me, them) = frames.iter().fold((0.0, 0.0), |(l, r), (_, f)| (l + f.me, r + f.them));
        if me > them { TranscriptSpeaker::Me } else { TranscriptSpeaker::Them }
    };
    let owned_total = mine + theirs;
    if owned_total == 0 || mine.max(theirs) as f64 / owned_total as f64 >= SOLE_SHARE {
        return vec![(majority, segment.start, text)];
    }

    // A mixed segment: its words are spread over its speech frames by length (Whisper's word times lag by up to a
    // second, so they are not used); each word takes the owner of most of its frames.
    let owned: Vec<(usize, TranscriptSpeaker)> = frames.iter().filter_map(|(k, f)| f.owner.map(|o| (*k, o))).collect();
    let words: Vec<&str> = text.split_whitespace().collect();
    let weight = |w: &str| w.chars().filter(|c| c.is_alphanumeric()).count().max(1);
    let total: usize = words.iter().map(|w| weight(w)).sum();
    let mut found: Vec<Option<TranscriptSpeaker>> = Vec::with_capacity(words.len());
    let mut times: Vec<Option<f64>> = Vec::with_capacity(words.len());
    let mut pos = 0;
    for word in &words {
        let k = weight(word);
        let lo = pos * owned.len() / total;
        let hi = ((pos + k) * owned.len() / total).max(lo + 1).min(owned.len());
        let share = owned.get(lo..hi).unwrap_or_default();
        let me = share.iter().filter(|(_, o)| *o == TranscriptSpeaker::Me).count();
        found.push(
            (!share.is_empty())
                .then(|| if me * 2 >= share.len() { TranscriptSpeaker::Me } else { TranscriptSpeaker::Them }),
        );
        times.push(share.first().map(|(k, _)| (*k * FRAME) as f64 / f64::from(SAMPLE_RATE)));
        pos += k;
    }
    // A word without frames follows the previous word (the first one, the segment's majority).
    let mut sides: Vec<TranscriptSpeaker> = found
        .iter()
        .scan(majority, |prev, s| {
            *prev = s.unwrap_or(*prev);
            Some(*prev)
        })
        .collect();
    // A lone word between two words of the other speaker follows them.
    for i in 1..sides.len().saturating_sub(1) {
        if sides[i - 1] == sides[i + 1] && sides[i] != sides[i - 1] {
            sides[i] = sides[i - 1];
        }
    }
    let mut out: Vec<(TranscriptSpeaker, f64, String)> = Vec::new();
    for ((word, side), at) in words.iter().zip(sides).zip(times) {
        match out.last_mut() {
            Some((speaker, _, text)) if *speaker == side => {
                text.push(' ');
                text.push_str(word);
            }
            _ => out.push((side, at.unwrap_or(segment.start).max(segment.start), (*word).to_string())),
        }
    }
    out
}

/// `[mm:ss] Me: …` lines; labels come from the caller (UI language, contact name).
pub fn format_transcript(lines: &[TranscriptLine], me: &str, them: &str) -> String {
    format_transcript_with_neutral(lines, me, them, them)
}

/// Like [`format_transcript`], with a separate label for mono/mixed recordings whose speaker is unknowable.
pub fn format_transcript_with_neutral(lines: &[TranscriptLine], me: &str, them: &str, neutral: &str) -> String {
    lines
        .iter()
        .map(|l| {
            let secs = l.start_sec.max(0.0) as u64;
            let label = match l.speaker {
                TranscriptSpeaker::Me => me,
                TranscriptSpeaker::Them => them,
                TranscriptSpeaker::Neutral => neutral,
            };
            format!("[{:02}:{:02}] {label}: {}", secs / 60, secs % 60, l.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs the user's summary command (`SummaryConfig::command`) with the transcript on stdin; returns its stdout.
/// The command line is split like a shell would (quotes respected); runs hidden, 3-minute timeout.
pub fn summarize(command: &str, transcript: &str) -> Result<String> {
    run_command(command, transcript, SUMMARY_TIMEOUT)
}

/// Splits a command line into arguments. Single and double quotes group words and are removed; backslashes are
/// literal so Windows paths work unquoted.
pub fn split_command(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_arg = false;
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_arg = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_arg = true;
            }
        }
    }
    if in_arg {
        args.push(cur);
    }
    args
}

/// On Windows, `Command::new("claude")` only finds `claude.exe`; tools installed by npm and friends are `.cmd`
/// shims. A bare name is therefore looked up on `PATH` with the `PATHEXT` extensions; std runs `.cmd`/`.bat`
/// through `cmd.exe` with proper argument escaping.
fn resolve_program(program: &str) -> std::path::PathBuf {
    let given = std::path::PathBuf::from(program);
    if !cfg!(windows) || given.extension().is_some() || given.components().count() > 1 {
        return given;
    }
    let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let dirs = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
    for dir in dirs {
        for ext in exts.split(';').filter(|e| !e.is_empty()) {
            let candidate = dir.join(format!("{program}{}", ext.to_ascii_lowercase()));
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    given
}

fn run_command(command: &str, input: &str, timeout: Duration) -> Result<String> {
    let args = split_command(command);
    let (program, rest) = args.split_first().context("summary command is empty")?;
    let mut cmd = Command::new(resolve_program(program));
    cmd.args(rest).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    crate::hide_console(&mut cmd);
    let mut child = cmd.spawn().with_context(|| format!("starting summary command `{program}`"))?;

    // Pipes are serviced on their own threads so a chatty child cannot deadlock against a full pipe.
    let mut stdin = child.stdin.take().context("summary stdin")?;
    let input = input.to_owned();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let mut stdout = child.stdout.take().context("summary stdout")?;
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let mut stderr = child.stderr.take().context("summary stderr")?;
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("waiting for summary command")? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("summary command timed out after {} s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = writer.join();
    let stdout = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    if !status.success() {
        bail!("summary command failed ({status}): {}", stderr.trim().chars().take(300).collect::<String>());
    }
    Ok(stdout.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_commands() {
        assert_eq!(split_command(r#"claude -p --model sonnet"#), ["claude", "-p", "--model", "sonnet"]);
        assert_eq!(
            split_command(r#""C:\Program Files\x\y.exe" --system-prompt 'Özetle: kısa' --x="a b" """#),
            [r"C:\Program Files\x\y.exe", "--system-prompt", "Özetle: kısa", "--x=a b", ""]
        );
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn formats_transcript() {
        let lines = [
            TranscriptLine { speaker: TranscriptSpeaker::Me, start_sec: 0.8, text: "Alo".into() },
            TranscriptLine { speaker: TranscriptSpeaker::Them, start_sec: 75.2, text: "Merhaba".into() },
            TranscriptLine { speaker: TranscriptSpeaker::Neutral, start_sec: 80.0, text: "Görüşürüz".into() },
        ];
        assert_eq!(
            format_transcript_with_neutral(&lines, "Ben", "Ayşe Örnek", "İki taraf"),
            "[00:00] Ben: Alo\n[01:15] Ayşe Örnek: Merhaba\n[01:20] İki taraf: Görüşürüz"
        );
        assert_eq!(format_transcript(&lines[..2], "Ben", "Ayşe"), "[00:00] Ben: Alo\n[01:15] Ayşe: Merhaba");
    }

    #[test]
    fn empty_command_is_an_error() {
        assert!(summarize("  ", "x").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn pipes_transcript_through_command() {
        // `findstr ".*"` echoes stdin on Windows.
        let out = summarize(r#"findstr ".*""#, "birinci\nikinci").unwrap();
        assert_eq!(out.lines().map(str::trim).collect::<Vec<_>>(), ["birinci", "ikinci"]);
    }

    #[cfg(windows)]
    #[test]
    fn times_out() {
        let err = run_command("ping -n 20 127.0.0.1", "", Duration::from_millis(300)).unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }

    const SR: usize = SAMPLE_RATE as usize;

    /// A tone well above the speech level (about -12 dBFS) for `secs` (start, end) ranges, silence elsewhere.
    fn channel(total_secs: f64, speech: &[(f64, f64)]) -> Vec<i16> {
        (0..(total_secs * SR as f64) as usize)
            .map(|i| {
                let t = i as f64 / SR as f64;
                if speech.iter().any(|&(a, b)| t >= a && t < b) {
                    (8000.0 * (t * 2.0 * 440.0 * std::f64::consts::PI).sin()) as i16
                } else {
                    0
                }
            })
            .collect()
    }

    fn opts() -> TranscribeOptions {
        TranscribeOptions { language: "tr".into(), prompt: String::new(), plus_room_counts: false }
    }

    fn seg(start: f64, end: f64, text: &str) -> Segment {
        Segment { start, end, text: format!(" {text}"), no_speech_prob: None, avg_logprob: None }
    }

    /// Answers a whole call with fixed segments and records how long the audio it got was.
    struct Scripted {
        segments: Vec<Segment>,
        got_secs: std::sync::Mutex<Option<f64>>,
    }

    impl Scripted {
        fn new(segments: Vec<Segment>) -> Self {
            Self { segments, got_secs: std::sync::Mutex::new(None) }
        }
    }

    impl Transcriber for Scripted {
        fn transcribe(&self, _: &[f32], _: &TranscribeOptions) -> Result<Vec<Segment>> {
            panic!("a stereo call is transcribed as a whole");
        }
        fn transcribe_call(&self, samples: &[f32], _: &TranscribeOptions) -> Result<Vec<Segment>> {
            *self.got_secs.lock().unwrap() = Some(samples.len() as f64 / SR as f64);
            Ok(self.segments.clone())
        }
        fn describe(&self) -> String {
            "scripted".into()
        }
    }

    fn write_wav(path: &Path, channels: u16, rate: u32, samples: &[i16]) {
        let format = hound::SampleFormat::Int;
        let spec = hound::WavSpec { channels, sample_rate: rate, bits_per_sample: 16, sample_format: format };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for s in samples {
            w.write_sample(*s).unwrap();
        }
        w.finalize().unwrap();
    }

    fn stereo(me: &[i16], them: &[i16]) -> Vec<i16> {
        me.iter().zip(them).flat_map(|(l, r)| [*l, *r]).collect()
    }

    #[test]
    fn long_pauses_are_cut_to_a_third_of_a_second_and_map_back() {
        // Me speaks 0-1 s, them 3-4 s, 5 s in all (frames 0-49 and 150-199 are speech).
        let me = channel(5.0, &[(0.0, 1.0)]);
        let them = channel(5.0, &[(3.0, 4.0)]);
        let s = Squeezed::new(&me, &them);
        // Speech is widened by 10 frames (frames 0-59 and 140-209), then each pause keeps 15 frames: 60 + 15 + 70 + 15.
        assert_eq!(s.keep.len(), 160);
        assert_eq!(s.mix.len(), 160 * FRAME);
        assert_eq!(&s.keep[58..62], &[58, 59, 60, 61]);
        assert_eq!(s.keep[74], 74);
        assert_eq!(s.keep[75], 140, "the rest of the 2 s pause is gone");
        // Times map back to the call: inside the first speech, and right after the cut.
        assert!((s.original_secs(0.5) - 0.5).abs() < 1e-9);
        assert!((s.original_secs(1.5) - 2.8).abs() < 1e-9);
        assert!((s.original_secs(1.51) - 2.81).abs() < 1e-6);
        assert!((s.original_secs(99.0) - 4.5).abs() < 1e-9, "past the end: the end of the last kept frame");
        // Frame owners come from the clean channels.
        assert_eq!(s.frames[10].owner, Some(TranscriptSpeaker::Me));
        assert_eq!(s.frames[170].owner, Some(TranscriptSpeaker::Them));
        assert_eq!(s.frames[100].owner, None);
    }

    /// Answers each request with one segment over its first second and records how long each one was.
    struct Windowed(std::sync::Mutex<Vec<f64>>);

    impl Transcriber for Windowed {
        fn transcribe(&self, _: &[f32], _: &TranscribeOptions) -> Result<Vec<Segment>> {
            panic!("a stereo call is transcribed as a whole");
        }
        fn transcribe_call(&self, samples: &[f32], _: &TranscribeOptions) -> Result<Vec<Segment>> {
            let mut got = self.0.lock().unwrap();
            got.push(samples.len() as f64 / SR as f64);
            Ok(vec![seg(0.0, 1.0, &format!("Bölüm {}", got.len()))])
        }
        fn describe(&self) -> String {
            "windowed".into()
        }
    }

    #[test]
    fn a_long_call_is_sent_in_windows_cut_in_pauses() {
        // Me speaks 2 s of every 3 s for 150 s: the shortened call is about 135 s.
        let bursts: Vec<(f64, f64)> = (0..50).map(|k| (3.0 * k as f64, 3.0 * k as f64 + 2.0)).collect();
        let me = channel(150.0, &bursts);
        let them = vec![0_i16; me.len()];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("call.wav");
        write_wav(&path, 2, SAMPLE_RATE, &stereo(&me, &them));
        let squeezed_secs = Squeezed::new(&me, &them).mix.len() as f64 / SR as f64;

        let engine = Windowed(std::sync::Mutex::new(Vec::new()));
        let lines = transcribe_wav(&path, &engine, &opts(), &mut || true).unwrap();
        let sent = engine.0.lock().unwrap().clone();
        assert!(sent.len() >= 3, "{sent:?}");
        assert!(sent.iter().all(|&s| s <= 60.0 + 1e-9), "no request is longer than a minute: {sent:?}");
        assert!((sent.iter().sum::<f64>() - squeezed_secs).abs() < 1e-6, "every frame is sent once: {sent:?}");
        // Each window's segment maps back to the call's own time, and every window after the first starts in a pause.
        assert_eq!(lines.len(), sent.len());
        assert_eq!(lines[0].start_sec, 0.0);
        for pair in lines.windows(2) {
            assert!(pair[1].start_sec > pair[0].start_sec + 40.0, "{} {}", pair[0].start_sec, pair[1].start_sec);
        }
        for line in &lines[1..] {
            assert!(line.start_sec % 3.0 >= 2.0, "a window starts in speech: {}", line.start_sec);
        }
    }

    #[test]
    fn silence_only_sends_nothing() {
        let quiet = vec![0_i16; 3 * SR];
        assert!(Squeezed::new(&quiet, &quiet).mix.is_empty());
    }

    #[test]
    fn segments_go_to_the_channel_that_speaks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("call.wav");
        let me = channel(5.0, &[(0.0, 1.0)]);
        let them = channel(5.0, &[(3.0, 4.0)]);
        write_wav(&path, 2, SAMPLE_RATE, &stereo(&me, &them));
        // Squeezed times: me 0-1.2 s, them 1.5-2.9 s (it starts at 2.8 s in the call).
        let engine = Scripted::new(vec![seg(0.0, 1.0, "Alo, merhaba."), seg(1.5, 2.9, "Buyurun efendim.")]);
        let lines = transcribe_wav(&path, &engine, &opts(), &mut || true).unwrap();
        assert!((engine.got_secs.lock().unwrap().unwrap() - 3.2).abs() < 1e-9, "the call is sent once, shortened");
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[0].speaker, lines[0].text.as_str()), (TranscriptSpeaker::Me, "Alo, merhaba."));
        assert_eq!((lines[1].speaker, lines[1].text.as_str()), (TranscriptSpeaker::Them, "Buyurun efendim."));
        assert!((lines[1].start_sec - 2.8).abs() < 1e-6, "{}", lines[1].start_sec);
    }

    #[test]
    fn a_mixed_segment_is_split_by_word() {
        // Me speaks 0-1 s, them right after, 1-2 s: Whisper returns both in one segment.
        let me = channel(3.0, &[(0.0, 1.0)]);
        let them = channel(3.0, &[(1.0, 2.0)]);
        let s = Squeezed::new(&me, &them);
        let pieces = assign_segment(&seg(0.0, 2.0, "Merhaba arkadaş buyurun efendim"), &s, &opts());
        let got: Vec<(TranscriptSpeaker, &str)> = pieces.iter().map(|(w, _, t)| (*w, t.as_str())).collect();
        assert_eq!(got, [(TranscriptSpeaker::Me, "Merhaba arkadaş"), (TranscriptSpeaker::Them, "buyurun efendim")]);
        assert!((pieces[1].1 - 1.0).abs() < 0.05, "the second speaker starts where its frames start: {}", pieces[1].1);
    }

    #[test]
    fn a_mostly_one_sided_segment_stays_whole() {
        // Them 0-0.2 s ("hı hı"), me 0.2-2 s: 10 of 100 owned frames are theirs, under a quarter.
        let me = channel(3.0, &[(0.2, 2.0)]);
        let them = channel(3.0, &[(0.0, 0.2)]);
        let s = Squeezed::new(&me, &them);
        let pieces = assign_segment(&seg(0.0, 2.0, "Evet dediğim gibi yarın gelirim"), &s, &opts());
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].0, TranscriptSpeaker::Me);
    }

    #[test]
    fn hallucinated_segments_are_dropped_and_lines_of_one_speaker_join() {
        let me = channel(10.0, &[(0.0, 9.0)]);
        let them = vec![0_i16; me.len()];
        let s = Squeezed::new(&me, &them);
        let segs = [seg(0.0, 2.0, "Merhaba,"), seg(2.0, 4.0, "Altyazı M.K."), seg(4.0, 6.0, "nasılsınız?")];
        let lines = lines_from_segments(&segs, &s, &opts());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Merhaba, nasılsınız?");
        assert_eq!(lines[0].speaker, TranscriptSpeaker::Me);
        // A piece that starts 8 s or more after the line began opens a new line.
        let lines = lines_from_segments(&[seg(0.0, 2.0, "Bir."), seg(8.5, 9.0, "İki.")], &s, &opts());
        assert_eq!(lines.len(), 2);
    }

    struct Pieces;
    impl Transcriber for Pieces {
        fn transcribe(&self, samples: &[f32], _: &TranscribeOptions) -> Result<Vec<Segment>> {
            Ok(vec![seg(0.0, 1.0, &format!("{} örnek", samples.len() / SR))])
        }
        fn describe(&self) -> String {
            "pieces".into()
        }
    }

    #[test]
    fn a_mono_recording_keeps_the_utterance_path_with_a_neutral_speaker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mono.wav");
        write_wav(&path, 1, SAMPLE_RATE, &channel(6.0, &[(1.0, 2.0), (4.0, 5.0)]));
        let lines = transcribe_wav(&path, &Pieces, &opts(), &mut || true).unwrap();
        assert!(!lines.is_empty());
        assert!(lines.iter().all(|l| l.speaker == TranscriptSpeaker::Neutral));
        assert!(lines[0].start_sec < 1.5);
    }

    #[test]
    fn the_48_khz_fallback_is_resampled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fallback.wav");
        let tone = |hz: f64| -> Vec<i16> {
            let wave = |i: i32| 10_000.0 * (f64::from(i) / 48_000.0 * 2.0 * std::f64::consts::PI * hz).sin();
            (0..48_000).map(|i| wave(i) as i16).collect()
        };
        write_wav(&path, 1, 48_000, &tone(1_000.0));
        let (me, them) = read_wav_channels(&path).unwrap();
        assert!(me.is_empty());
        assert_eq!(them.len(), 16_000);
        let peak = |v: &[i16]| v[100..v.len() - 100].iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak(&them) > 9_000, "speech band passes: {}", peak(&them));
        // 12 kHz cannot exist at 16 kHz; the filter removes it instead of folding it down to 4 kHz.
        assert!(peak(&resample_48k_to_16k(&tone(12_000.0))) < 1_000);
    }

    #[test]
    fn other_formats_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("8k.wav");
        write_wav(&path, 1, 8_000, &[0; 800]);
        assert!(transcribe_wav(&path, &Pieces, &opts(), &mut || true).is_err());
    }

    /// Phone note 5: the caller is asked before every window, so it can wait there while the next call is
    /// transcribed live; a `false` stops before the next request.
    #[test]
    fn the_caller_is_asked_before_every_window() {
        let bursts: Vec<(f64, f64)> = (0..50).map(|k| (3.0 * k as f64, 3.0 * k as f64 + 2.0)).collect();
        let me = channel(150.0, &bursts);
        let them = vec![0_i16; me.len()];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("call.wav");
        write_wav(&path, 2, SAMPLE_RATE, &stereo(&me, &them));

        let engine = Windowed(std::sync::Mutex::new(Vec::new()));
        // Each ask sees how many requests went out before it.
        let mut asked = Vec::new();
        transcribe_wav(&path, &engine, &opts(), &mut || {
            asked.push(engine.0.lock().unwrap().len());
            true
        })
        .unwrap();
        let sent = engine.0.lock().unwrap().len();
        assert!(sent >= 3);
        assert_eq!(asked, (0..sent).collect::<Vec<_>>());

        let engine = Windowed(std::sync::Mutex::new(Vec::new()));
        let mut left = 1;
        let stopped = transcribe_wav(&path, &engine, &opts(), &mut || {
            left -= 1;
            left >= 0
        });
        assert!(stopped.is_err());
        assert_eq!(engine.0.lock().unwrap().len(), 1, "no request after the stop");
    }

    /// Phone note 6: with steady background noise no frame is quiet, yet each window still ends in a gap between
    /// two words, not wherever its full length falls.
    #[test]
    fn a_noisy_call_is_cut_between_words() {
        // Me speaks 2.2 s of every 2.5 s for 150 s; them carries noise at about -40 dBFS throughout.
        let bursts: Vec<(f64, f64)> = (0..60).map(|k| (2.5 * k as f64, 2.5 * k as f64 + 2.2)).collect();
        let me = channel(150.0, &bursts);
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let them: Vec<i16> = (0..me.len())
            .map(|_| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                ((seed >> 33) % 1_135) as i16 - 567
            })
            .collect();
        let s = Squeezed::new(&me, &them);
        assert!(s.speech.iter().all(|&x| x), "the noise keeps every frame above the quiet level");
        let windows = s.windows();
        assert!(windows.len() >= 3, "{windows:?}");
        for &(a, _) in &windows[1..] {
            let at = (s.keep[a] * FRAME) as f64 / SR as f64;
            assert!(at % 2.5 >= 2.2, "a window starts in a word at {at} s");
        }
    }
}
