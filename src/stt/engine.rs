//! Transcriber abstraction and text clean-up.

use std::io::Cursor;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;

/// A speech engine failure, kept apart from an unreadable recording: the call stays in the queue and is transcribed
/// again later, because the recording itself is fine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TranscribeError {
    /// The engine process is gone (exited, killed, connection refused); it has to be started again.
    #[error("speech engine stopped: {0}")]
    Gone(String),
    /// The request did not complete (timeout, broken connection) while the engine still runs.
    #[error("speech engine request failed: {0}")]
    Request(String),
    /// The engine answered with an error or with something that is not a transcript.
    #[error("speech engine response failed: {0}")]
    Response(String),
}

impl TranscribeError {
    pub fn is_gone(&self) -> bool {
        matches!(self, Self::Gone(_))
    }

    /// The engine error somewhere in `e`'s chain, if the failure came from the engine (not from the recording).
    pub fn find(e: &anyhow::Error) -> Option<&TranscribeError> {
        e.chain().find_map(|c| c.downcast_ref::<TranscribeError>())
    }
}

#[derive(Debug, Clone)]
pub struct TranscribeOptions {
    /// Whisper language code ("tr", "en", "auto").
    pub language: String,
    /// Initial prompt (domain words). Never conditioned on previous text: that makes whisper repeat itself.
    pub prompt: String,
    /// Rewrite "3-1" → "3+1" (see `Profile::plus_room_counts`).
    pub plus_room_counts: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Seconds from the start of the submitted audio.
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub no_speech_prob: Option<f32>,
    pub avg_logprob: Option<f32>,
}

pub trait Transcriber: Send + Sync {
    /// Transcribes mono 16 kHz samples in [-1, 1]. Implementations must be safe to call from several threads
    /// (calls may be serialised internally). Engine failures carry a [`TranscribeError`] in the error chain.
    fn transcribe(&self, samples: &[f32], opts: &TranscribeOptions) -> Result<Vec<Segment>>;

    /// A live utterance. Backends that also serve whole-call jobs let these go first, so live lines do not wait.
    fn transcribe_live(&self, samples: &[f32], opts: &TranscribeOptions) -> Result<Vec<Segment>> {
        self.transcribe(samples, opts)
    }

    /// A whole call, or a window of up to a minute of one (see [`super::postcall`]): no previous-text context,
    /// which makes Whisper repeat itself over long audio, and a time limit that grows with the length of the audio.
    fn transcribe_call(&self, samples: &[f32], opts: &TranscribeOptions) -> Result<Vec<Segment>> {
        self.transcribe(samples, opts)
    }

    /// False once the engine stopped working (its process ended, or it no longer answers), so a caller can tell a
    /// dead engine, which is restarted, from one failed request.
    fn is_alive(&self) -> bool {
        true
    }

    /// Ends the engine process now, even while other holders keep a reference (an engine restart must not leave
    /// two models loaded in the GPU's memory).
    fn stop(&self) {}

    /// Short description for the UI, e.g. "large-v3-turbo · GPU".
    fn describe(&self) -> String;
}

/// Whisper invents these on silence and tones; matched against the whole segment text, which may repeat them
/// ("Altyazı M.K. Altyazı M.K."). The phrases are the ones seen on real calls (wiki, 26.11.2026 measurements):
/// subtitle credits, music tags and YouTube sign-offs.
static HALLUCINATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^[\s.!,:;-]*(?:(?:",
        r"altyaz[ıi](?:lar)?\s*:?(?:\s*m\.?\s?k\.?)?|",
        // Credits name someone after a colon or "by": "Çeviri: X", "Subtitles by X". A bare "çeviri" is a word.
        r"(?:subtitles?|translated|çeviri|altyazı)\s*(?::|\bby\b)\s*[\p{L}.]+(?:\s+[\p{L}.]+)?|",
        r"[(\[]?\s*müzik\s*[)\]]?|♪+|",
        r"[İiIı]zlediğiniz\s+için\s+teşekkür\s+ederim|",
        r"abone\s+olmay[ıi]\s+unutmay[ıi]n|",
        // A goodbye at the end of a call ("görüşürüz") comes out as the YouTube sign-off (seen on a real call).
        r"bir\s+sonraki\s+videoda\s+görüş(?:ürüz|mek\s+üzere)|",
        r"videoyu\s+beğenmeyi\s+unutmay[ıi]n|",
        r"thanks\s+for\s+watching|thank\s+you\s+for\s+watching",
        r")[\s.!,:;-]*)+$"
    ))
    .expect("static regex")
});

/// Letters that do not occur in Turkish: Whisper produces Icelandic or Nordic text on short or quiet audio even
/// when the language is set to Turkish (seen on real calls).
const NOT_TURKISH: &[char] = &['ð', 'þ', 'æ', 'ø', 'å', 'ß', 'Ð', 'Þ', 'Æ', 'Ø', 'Å'];

/// "3 artı bir", "3 Artı Bir", "3-1", "2 + 0": digit 1–6, a joiner, then bir/1/sıfır/0.
static PLUS_ROOM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b([1-6])\s*(?:art[ıi]|\+|-)\s*(bir|1|s[ıi]f[ıi]r|0)\b").expect("static regex"));

/// Joins the trustworthy segments into one line: drops empty text, known hallucinations (e.g. "Altyazı M.K.",
/// "(Müzik)", "İzlediğiniz için teşekkür ederim", "Thanks for watching", an echo of the prompt), non-Turkish
/// letters when the language is Turkish, segments with `no_speech_prob > 0.6` or `avg_logprob < -1.0`, and
/// repetition loops (see [`collapse_repeats`]); applies `plus_room_counts`.
///
/// Segment texts are concatenated without a separator: whisper sometimes splits a word across two segments and
/// puts the leading space inside the text itself.
pub fn clean_text(segments: &[Segment], opts: &TranscribeOptions) -> String {
    let prompt = fold(&opts.prompt);
    let prompt_sentences: Vec<String> =
        opts.prompt.split(['.', '!', '?']).map(fold).filter(|s| s.split(' ').count() >= 2).collect();
    let turkish = opts.language.eq_ignore_ascii_case("tr");
    let mut joined = String::new();
    for seg in segments {
        let text = seg.text.trim();
        if text.is_empty()
            || HALLUCINATION.is_match(text)
            || seg.no_speech_prob.is_some_and(|p| p > 0.6)
            || seg.avg_logprob.is_some_and(|p| p < -1.0)
            || echoes_prompt(text, &prompt, &prompt_sentences)
            || (turkish && text.contains(NOT_TURKISH))
        {
            continue;
        }
        let Some(kept) = collapse_repeats(text) else { continue };
        if seg.text.starts_with(char::is_whitespace) {
            joined.push(' ');
        }
        joined.push_str(&kept);
    }
    let text = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if opts.plus_room_counts { plus_room_counts(&text) } else { text }
}

/// Whisper fills silence by repeating itself ("aynı sözün tekrarı"). A phrase of 2–8 words said three or more
/// times in a row, or one word five or more times, is kept once. `None` when the repeats made up two thirds of the
/// segment or more: then the whole segment is a loop, not speech. Words compare case- and punctuation-blind.
fn collapse_repeats(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let folded: Vec<String> = words.iter().map(|w| fold(w)).collect();
    let mut kept: Vec<&str> = Vec::with_capacity(words.len());
    let mut removed = 0;
    let mut i = 0;
    while i < words.len() {
        let mut best = (1, 1); // (width, copies)
        for width in 1..=8.min((words.len() - i) / 3) {
            let pattern = &folded[i..i + width];
            let mut copies = 1;
            while folded.get(i + copies * width..i + (copies + 1) * width) == Some(pattern) {
                copies += 1;
            }
            let enough = if width == 1 { copies >= 5 } else { copies >= 3 };
            if enough && copies * width > best.0 * best.1 {
                best = (width, copies);
            }
        }
        let (width, copies) = best;
        kept.extend_from_slice(&words[i..i + width]);
        removed += (copies - 1) * width;
        i += copies * width;
    }
    (removed * 3 < words.len() * 2).then(|| kept.join(" "))
}

/// Lower-cases and strips punctuation so that texts can be compared regardless of formatting.
fn fold(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .replace('İ', "i")
        .replace('I', "ı")
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// True when `text` is nothing but (a stretch of) the initial prompt.
fn echoes_prompt(text: &str, prompt: &str, sentences: &[String]) -> bool {
    let t = fold(text);
    if t.is_empty() || prompt.is_empty() {
        return false;
    }
    t == prompt || (t.split(' ').count() >= 3 && prompt.contains(&t)) || sentences.contains(&t)
}

/// Rewrites "3 artı bir" and its misspellings as "3+1", leaving dates such as "2024-11" or "5-1-2024" alone.
pub fn plus_room_counts(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for caps in PLUS_ROOM.captures_iter(text) {
        let Some(whole) = caps.get(0) else { continue };
        let before = text[..whole.start()].chars().next_back();
        let rest = &text[whole.end()..];
        let date_like = before.is_some_and(|c| matches!(c, '-' | '/' | '.' | ':' | '+'))
            || (rest.starts_with(['-', '/', '.', ':']) && rest[1..].starts_with(|d: char| d.is_ascii_digit()));
        if date_like {
            continue;
        }
        let second = match caps[2].to_lowercase().as_str() {
            "bir" | "1" => '1',
            _ => '0',
        };
        out.push_str(&text[last..whole.start()]);
        out.push_str(&caps[1]);
        out.push('+');
        out.push(second);
        last = whole.end();
    }
    out.push_str(&text[last..]);
    out
}

/// Peak-normalises to 0.9 (phone audio is often quiet; whisper does better on normalised input).
pub fn normalize(samples: &[f32]) -> Vec<f32> {
    let peak = samples.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
    if peak < 1e-4 {
        return samples.to_vec();
    }
    let gain = 0.9 / peak;
    samples.iter().map(|s| s * gain).collect()
}

/// 16-bit PCM WAV (mono) of `samples` at `rate`, in memory.
pub fn wav_bytes(samples: &[f32], rate: u32) -> Vec<u8> {
    let spec =
        hound::WavSpec { channels: 1, sample_rate: rate, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut cursor = Cursor::new(Vec::with_capacity(44 + samples.len() * 2));
    // Writing to an in-memory buffer cannot fail.
    let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("in-memory WAV header");
    for s in samples {
        writer.write_sample((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).expect("in-memory WAV sample");
    }
    writer.finalize().expect("in-memory WAV finalize");
    cursor.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(text: &str, nsp: f32, lp: f32) -> Segment {
        Segment { start: 0.0, end: 1.0, text: text.into(), no_speech_prob: Some(nsp), avg_logprob: Some(lp) }
    }

    fn opts(plus: bool) -> TranscribeOptions {
        TranscribeOptions {
            language: "tr".into(),
            prompt: "Alo, merhaba. Telefon görüşmesi. Örnek Emlak, daire, 2+1, 3+1.".into(),
            plus_room_counts: plus,
        }
    }

    #[test]
    fn drops_hallucinations_and_low_confidence() {
        let segs = [
            seg(" Altyazı M.K.", 0.1, -0.3),
            seg(" Altyazı: M.K. Altyazı: M.K.", 0.1, -0.3),
            seg(" (Müzik)", 0.1, -0.3),
            seg(" [Müzik]", 0.1, -0.3),
            seg(" ♪♪♪", 0.1, -0.3),
            seg(" İzlediğiniz için teşekkür ederim.", 0.1, -0.3),
            seg(" Abone olmayı unutmayın", 0.1, -0.3),
            seg(" Thanks for watching!", 0.1, -0.3),
            seg(" Bir sonraki videoda görüşürüz.", 0.1, -0.3),
            seg(" Bir sonraki videoda görüşmek üzere!", 0.1, -0.3),
            seg(" Videoyu beğenmeyi unutmayın.", 0.1, -0.3),
            seg(" Alo, merhaba. Telefon görüşmesi.", 0.1, -0.3),
            seg(" Merhaba hocam", 0.9, -0.3),
            seg(" Selam", 0.1, -1.5),
            seg(" Evet buyurun.", 0.1, -0.3),
        ];
        assert_eq!(clean_text(&segs, &opts(false)), "Evet buyurun.");
        for credit in [" Altyazı M.K. Altyazı M.K.", " Çeviri: Ayşe Örnek", " Subtitles by Örnek", " ♪ (Müzik) ♪"]
        {
            assert_eq!(clean_text(&[seg(credit, 0.1, -0.3)], &opts(false)), "", "{credit}");
        }
        // Icelandic letters cannot be Turkish speech; with another language they stay.
        assert_eq!(clean_text(&[seg(" Takk fyrir, þetta er gott", 0.1, -0.3)], &opts(false)), "");
        let mut en = opts(false);
        en.language = "auto".into();
        assert_eq!(clean_text(&[seg(" Þetta", 0.1, -0.3)], &en), "Þetta");
    }

    #[test]
    fn keeps_real_sentences_that_look_like_credits() {
        for real in [" Çeviri yapmamız lazım.", " Müzik sesi geliyor.", " Altyazılı film izledik."] {
            assert_eq!(clean_text(&[seg(real, 0.1, -0.3)], &opts(false)), real.trim(), "{real}");
        }
    }

    #[test]
    fn repetition_loops_are_dropped_or_collapsed() {
        let clean = |t: &str| clean_text(&[seg(t, 0.1, -0.3)], &opts(false));
        // Nothing but a loop: dropped.
        assert_eq!(clean(" Tekrar eden söz. Tekrar eden söz. Tekrar eden söz."), "");
        assert_eq!(clean(" Teşekkürler teşekkürler teşekkürler teşekkürler teşekkürler"), "");
        // Speech followed by a loop: the speech stays and the phrase is kept once.
        assert_eq!(
            clean(" Yarın saat onda ofiste olurum, size de uyar mı? Hoşça kalın. Hoşça kalın. Hoşça kalın."),
            "Yarın saat onda ofiste olurum, size de uyar mı? Hoşça kalın."
        );
        // Ordinary repetition in speech is left alone.
        assert_eq!(clean(" Evet evet evet, tamam."), "Evet evet evet, tamam.");
        assert_eq!(clean(" Görüşürüz, görüşürüz, görüşürüz."), "Görüşürüz, görüşürüz, görüşürüz.");
    }

    #[test]
    fn keeps_short_greeting_in_prompt() {
        assert_eq!(clean_text(&[seg(" Alo", 0.1, -0.2)], &opts(false)), "Alo");
    }

    #[test]
    fn joins_split_words_without_space() {
        let segs = [seg(" Daire gayreyle il", 0.1, -0.2), seg("gileniyorum.", 0.1, -0.2)];
        assert_eq!(clean_text(&segs, &opts(false)), "Daire gayreyle ilgileniyorum.");
    }

    #[test]
    fn plus_room_variants() {
        for src in ["3 artı bir", "3 Artı Bir", "3-1", "3 + 1", "3 ARTI 1"] {
            assert_eq!(plus_room_counts(&format!("bir {src} daire")), "bir 3+1 daire", "{src}");
        }
        assert_eq!(plus_room_counts("2 artı sıfır"), "2+0");
        assert_eq!(plus_room_counts("2024-11 tarihli"), "2024-11 tarihli");
        assert_eq!(plus_room_counts("5-1-2024"), "5-1-2024");
        assert_eq!(plus_room_counts("7-1"), "7-1");
        assert_eq!(clean_text(&[seg(" 3-1 olur", 0.1, -0.2)], &opts(true)), "3+1 olur");
        assert_eq!(clean_text(&[seg(" 3-1 olur", 0.1, -0.2)], &opts(false)), "3-1 olur");
    }

    #[test]
    fn normalize_peaks_at_point_nine() {
        let n = normalize(&[0.0, 0.1, -0.2]);
        assert!((n[2] + 0.9).abs() < 1e-6);
        assert_eq!(normalize(&[0.0; 4]), vec![0.0; 4]);
    }

    #[test]
    fn wav_roundtrip() {
        let bytes = wav_bytes(&[0.0, 0.5, -0.5], 16_000);
        let r = hound::WavReader::new(Cursor::new(bytes)).unwrap();
        assert_eq!((r.spec().channels, r.spec().sample_rate, r.len()), (1, 16_000, 3));
    }
}
