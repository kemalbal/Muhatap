//! Splits one channel of a call into utterances by energy, for live transcription.
//!
//! Algorithm (tuned on real phone calls in the Python prototype):
//! - 30 ms frames; a frame is speech when its RMS exceeds `max(0.006, 3 × p10)` where p10 is the 10th percentile of
//!   the last ~10 s of frame RMS values (adaptive noise floor).
//! - An utterance starts at the first speech frame minus 0.3 s of pre-roll (never before the buffer start).
//! - It ends after 0.7 s of continuous silence, or when it reaches 12 s.
//! - Utterances with less than 0.35 s of speech frames are dropped.
//! - The buffer is trimmed so memory stays bounded during long calls.
//!
//! OWNER: stt agent.

use std::collections::VecDeque;

/// Absolute RMS below which a frame is never speech, whatever the noise floor.
const MIN_THRESHOLD: f32 = 0.006;
/// Speech threshold as a multiple of the noise floor (10th percentile of recent frame RMS).
const FLOOR_FACTOR: f32 = 3.0;
/// Number of frame RMS values kept for the noise floor (about 10 s of 30 ms frames).
const FLOOR_WINDOW: usize = 330;

#[derive(Debug, Clone, PartialEq)]
pub struct Utterance {
    /// Seconds from the start of the channel.
    pub start_sec: f64,
    pub samples: Vec<f32>,
}

pub struct Segmenter {
    sample_rate: u32,
    frame: usize,
    silence_cut: usize,
    max_len: usize,
    min_speech: usize,
    pre_roll: usize,
    /// Samples not yet discarded; `buf[0]` has absolute index `buf_start`.
    buf: Vec<f32>,
    buf_start: usize,
    /// Absolute index up to which frame energy has been computed.
    processed: usize,
    /// Absolute index where the utterance in progress starts.
    utt_start: Option<usize>,
    silent: usize,
    speech: usize,
    floor: VecDeque<f32>,
}

impl Segmenter {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate as usize;
        Self {
            sample_rate,
            frame: sr * 30 / 1000,
            silence_cut: sr * 7 / 10,
            max_len: sr * 12,
            min_speech: sr * 35 / 100,
            pre_roll: sr * 3 / 10,
            buf: Vec::new(),
            buf_start: 0,
            processed: 0,
            utt_start: None,
            silent: 0,
            speech: 0,
            floor: VecDeque::with_capacity(FLOOR_WINDOW + 1),
        }
    }

    /// Feeds new samples; returns utterances completed by them.
    pub fn push(&mut self, samples: &[f32]) -> Vec<Utterance> {
        self.buf.extend_from_slice(samples);
        let mut out = Vec::new();
        while self.processed + self.frame <= self.buf_start + self.buf.len() {
            let i = self.processed - self.buf_start;
            let frame = &self.buf[i..i + self.frame];
            let rms = (frame.iter().map(|s| s * s).sum::<f32>() / self.frame as f32).sqrt();
            self.floor.push_back(rms);
            if self.floor.len() > FLOOR_WINDOW {
                self.floor.pop_front();
            }
            let threshold = MIN_THRESHOLD.max(FLOOR_FACTOR * self.noise_floor());
            let frame_start = self.processed;
            self.processed += self.frame;
            if rms > threshold {
                if self.utt_start.is_none() {
                    self.utt_start = Some(self.buf_start.max(frame_start.saturating_sub(self.pre_roll)));
                    self.speech = 0;
                }
                self.silent = 0;
                self.speech += self.frame;
            } else if self.utt_start.is_some() {
                self.silent += self.frame;
            }
            if let Some(start) = self.utt_start
                && (self.silent >= self.silence_cut || self.processed - start >= self.max_len)
            {
                out.extend(self.cut());
            }
        }
        // Keep memory bounded: without an utterance only the pre-roll of history is needed.
        let keep_from = self.utt_start.unwrap_or_else(|| self.processed.saturating_sub(self.pre_roll));
        if keep_from > self.buf_start {
            self.buf.drain(..keep_from - self.buf_start);
            self.buf_start = keep_from;
        }
        out
    }

    /// Flushes an utterance in progress (end of call).
    pub fn finish(&mut self) -> Vec<Utterance> {
        if self.utt_start.is_some() { self.cut().into_iter().collect() } else { Vec::new() }
    }

    /// 10th percentile (linear interpolation, like numpy) of the recent frame energies.
    fn noise_floor(&self) -> f32 {
        let mut v: Vec<f32> = self.floor.iter().copied().collect();
        v.sort_by(f32::total_cmp);
        let pos = 0.1 * (v.len() - 1) as f32;
        let lo = pos.floor() as usize;
        let hi = (lo + 1).min(v.len() - 1);
        v[lo] + (v[hi] - v[lo]) * (pos - lo as f32)
    }

    /// Ends the utterance in progress, returning it unless it held too little speech.
    fn cut(&mut self) -> Option<Utterance> {
        let start = self.utt_start.take()?;
        let kept = self.speech >= self.min_speech;
        self.silent = 0;
        self.speech = 0;
        kept.then(|| Utterance {
            start_sec: start as f64 / f64::from(self.sample_rate),
            samples: self.buf[start - self.buf_start..self.processed - self.buf_start].to_vec(),
        })
    }
}

/// Runs a whole channel through a fresh segmenter in 1 s steps (offline use).
pub fn segment_all(samples: &[f32], sample_rate: u32) -> Vec<Utterance> {
    let mut seg = Segmenter::new(sample_rate);
    let mut out = Vec::new();
    for chunk in samples.chunks(sample_rate as usize) {
        out.extend(seg.push(chunk));
    }
    out.extend(seg.finish());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 16_000;

    /// `secs` seconds of a 440 Hz tone at amplitude `amp`.
    fn tone(secs: f32, amp: f32) -> Vec<f32> {
        (0..(secs * SR as f32) as usize)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / SR as f32).sin())
            .collect()
    }

    fn silence(secs: f32) -> Vec<f32> {
        vec![0.0; (secs * SR as f32) as usize]
    }

    #[test]
    fn silence_yields_nothing() {
        assert!(segment_all(&silence(10.0), SR).is_empty());
    }

    #[test]
    fn tone_bursts_are_cut_at_silence() {
        let mut a = silence(1.0);
        a.extend(tone(1.5, 0.3));
        a.extend(silence(1.2));
        a.extend(tone(2.0, 0.3));
        a.extend(silence(1.5));
        let utts = segment_all(&a, SR);
        assert_eq!(utts.len(), 2, "{}", utts.len());
        // Pre-roll of 0.3 s before the burst.
        assert!((utts[0].start_sec - 0.7).abs() < 0.05, "{}", utts[0].start_sec);
        assert!((utts[1].start_sec - 3.4).abs() < 0.05, "{}", utts[1].start_sec);
        // 0.3 pre-roll + 1.5 burst + 0.7 silence.
        assert!((utts[0].samples.len() as f32 / SR as f32 - 2.5).abs() < 0.1);
    }

    #[test]
    fn short_blips_are_dropped() {
        let mut a = silence(1.0);
        a.extend(tone(0.2, 0.3));
        a.extend(silence(2.0));
        assert!(segment_all(&a, SR).is_empty());
    }

    #[test]
    fn long_speech_is_split_at_twelve_seconds() {
        let mut a = silence(0.5);
        // Brief gaps (below the 0.7 s cut) keep the noise floor low, like pauses between words.
        for _ in 0..9 {
            a.extend(tone(2.0, 0.3));
            a.extend(silence(0.3));
        }
        a.extend(silence(1.0));
        let utts = segment_all(&a, SR);
        assert!(utts.len() >= 2, "{}", utts.len());
        assert!(utts[0].samples.len() as f32 / SR as f32 <= 12.1);
    }

    #[test]
    fn finish_flushes_open_utterance() {
        let mut a = silence(0.5);
        a.extend(tone(2.0, 0.3));
        let mut seg = Segmenter::new(SR);
        assert!(seg.push(&a).is_empty());
        assert_eq!(seg.finish().len(), 1);
        assert!(seg.finish().is_empty());
    }

    #[test]
    fn chunking_does_not_change_result() {
        let mut a = silence(1.0);
        a.extend(tone(1.5, 0.2));
        a.extend(silence(1.5));
        a.extend(tone(1.0, 0.2));
        a.extend(silence(1.0));
        let whole = segment_all(&a, SR);
        let mut seg = Segmenter::new(SR);
        let mut odd = Vec::new();
        for c in a.chunks(7919) {
            odd.extend(seg.push(c));
        }
        odd.extend(seg.finish());
        assert_eq!(whole, odd);
    }

    /// Cuts the stereo test call; skipped when the asset is not on this machine.
    #[test]
    fn stereo_test_call_cut_times() {
        let path = std::env::var("MUHATAP_TEST_STEREO")
            .unwrap_or_else(|_| r"D:\Muhatap-dev\assets\test_call_stereo.wav".into());
        let Ok((me, them)) = crate::stt::postcall::read_channels(std::path::Path::new(&path)) else { return };
        let cuts = |s: &[f32]| segment_all(s, SR).iter().map(|u| u.start_sec).collect::<Vec<_>>();
        let (m, t) = (cuts(&me), cuts(&them));
        eprintln!("me {m:?} them {t:?}");
        let near = |got: &[f64], want: &[f64]| {
            got.len() == want.len() && got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.5)
        };
        assert!(near(&m, &[0.8, 11.8, 16.1]), "me {m:?}");
        assert!(near(&t, &[5.7, 20.4, 23.5]), "them {t:?}");
    }
}
