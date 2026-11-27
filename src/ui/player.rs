//! Playing a call's recording on its card. OWNER: ui agent.
//!
//! About 20 s after a call the runtime has its `call.wav` in the archive folder and tells the card
//! ([`Card::recording`]). The card then shows a small player row: play/pause, a seek bar and the time. The sound comes
//! from Windows' own MCI (`mciSendStringW` through `windows-sys`, no new crate), which plays the PCM WAV the recorder
//! writes. Every MCI call happens on the UI thread, so the player lives in the card window's state and need not be
//! `Send`. A [`Track`] stands between the row and MCI, so tests drive the row with a fake one.
//!
//! At most one recording is open: starting another card's stops and closes the one playing, and the track closes
//! (the sound stops) as soon as its card is gone or marked personal (its recording is deleted then). When a recording
//! cannot be played the row says so in one plain sentence and offers Windows' own player, as the list view's "Kaydı
//! dinle" does.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui::{self, Align, CornerRadius, Layout, Rect, RichText, Sense, Ui, Vec2, pos2};

use super::i18n::t;
use super::theme::{self, ACCENT, LINE, RED};
use crate::config::UiLanguage;
use crate::core::{CallPhase, Card, CardId};

/// The play button's glyph; both render with egui's bundled fonts (Noto Emoji), with or without Segoe UI.
const PLAY: &str = "\u{25b6}";
/// The pause button's glyph.
const PAUSE: &str = "\u{23f8}";
/// How often the bar moves while a recording plays.
const PLAYING_REPAINT: Duration = Duration::from_millis(250);
/// Height of the seek bar's clickable strip.
const BAR_HEIGHT: f32 = 18.0;

/// An open recording. The app uses Windows MCI; tests use a fake.
pub trait Track {
    /// Plays from `ms` into the recording; false when the device refused (the reason is in the log).
    fn play_from(&mut self, ms: u64) -> bool;
    fn pause(&mut self);
    /// Where playback is now, in ms.
    fn position_ms(&mut self) -> Option<u64>;
    /// The device says it has stopped (at the end, or never played). Paused is not stopped, and neither is an answer
    /// it could not give or a passing state such as "not ready": the row then waits for the next frame.
    fn stopped(&mut self) -> bool;
    /// The length the device reports, in ms, when it knows one. The WAV header gives it before the track is open.
    fn length_ms(&mut self) -> Option<u64> {
        None
    }
}

/// Opens a recording as a [`Track`]; `None` when it cannot be opened (the reason is in the log).
pub type Opener = Box<dyn Fn(&Path) -> Option<Box<dyn Track>>>;

/// The recording player of the card window.
pub struct Player {
    open: Opener,
    /// The recording open now and its card.
    track: Option<(CardId, Box<dyn Track>)>,
    /// The open track was told to play and has not been paused or reached its end since.
    playing: bool,
    /// The length the device gave for the open track, which replaces the header's.
    track_length: Option<u64>,
    /// Where each card's recording goes on from (ms); not listed means 0.
    resume: HashMap<CardId, u64>,
    /// The knob while the user drags it: the position is sent when the drag ends.
    dragging: Option<(CardId, u64)>,
    /// Cards whose recording could not be opened or played.
    failed: HashSet<CardId>,
    /// Cards marked personal: their recording is being deleted, so it is closed and not offered again.
    discarded: HashSet<CardId>,
    /// Each recording's length from its WAV header (ms), read once; `None` when the header cannot be read.
    lengths: HashMap<PathBuf, Option<u64>>,
    /// The open track's row was drawn this frame (see [`Player::end_frame`]).
    row_shown: bool,
}

impl Default for Player {
    fn default() -> Self {
        Self::with_opener(system_opener())
    }
}

/// What the user did on a player row this frame.
enum Action {
    Play,
    Pause,
    Seek(u64),
}

impl Player {
    /// A player that opens recordings with `open` (tests pass a fake).
    pub fn with_opener(open: Opener) -> Self {
        Self {
            open,
            track: None,
            playing: false,
            track_length: None,
            resume: HashMap::new(),
            dragging: None,
            failed: HashSet::new(),
            discarded: HashSet::new(),
            lengths: HashMap::new(),
            row_shown: false,
        }
    }

    /// Before the cards are drawn.
    pub fn begin_frame(&mut self) {
        self.row_shown = false;
    }

    /// After the cards are drawn: a recording whose row was not drawn (its card was folded under a newer call) is
    /// paused, so it does not play on where nobody can stop it. Opening the card again lets it go on from there.
    pub fn end_frame(&mut self) {
        if self.playing
            && !self.row_shown
            && let Some((card, _)) = self.track.as_ref()
        {
            let card = *card;
            self.pause(card);
        }
    }

    /// Closes the track when its card is gone (closed, or no card left), and forgets the cards that are gone.
    pub fn prune(&mut self, cards: &[Card]) {
        let present = |id: &CardId| cards.iter().any(|c| c.id == *id);
        if self.track.as_ref().is_some_and(|(id, _)| !present(id)) {
            self.close();
        }
        self.resume.retain(|id, _| present(id));
        self.failed.retain(present);
        self.discarded.retain(present);
        if self.dragging.is_some_and(|(id, _)| !present(&id)) {
            self.dragging = None;
        }
    }

    /// The card was marked personal and the runtime deletes its `call.wav` next. Windows does not delete a file an
    /// open device holds, so the track closes now (before the command leaves the UI), and the row is not offered again.
    pub fn discard(&mut self, card: CardId) {
        if self.track.as_ref().is_some_and(|(id, _)| *id == card) {
            self.close();
        }
        self.discarded.insert(card);
        self.resume.remove(&card);
        if self.dragging.is_some_and(|(id, _)| id == card) {
            self.dragging = None;
        }
    }

    /// Stops the sound and closes the device (dropping the track closes it).
    fn close(&mut self) {
        self.track = None;
        self.playing = false;
        self.track_length = None;
    }

    /// The recording's length when it can be offered: the file is there and its header reads. A file that is not
    /// there (not yet, or discarded later) is not cached, so the row comes back if the file does.
    fn length_of(&mut self, path: &Path) -> Option<u64> {
        if !path.is_file() {
            return None;
        }
        *self.lengths.entry(path.to_path_buf()).or_insert_with(|| wav_length_ms(path))
    }

    fn is_playing(&self, card: CardId) -> bool {
        self.playing && self.track.as_ref().is_some_and(|(id, _)| *id == card)
    }

    /// Follows the playing track: at its end (the device stopped, or the position reached the length) the row goes
    /// back to "play" at 0:00. Any other answer keeps it playing where it was, so the pause button still works.
    fn poll(&mut self, card: CardId, length: u64) -> u64 {
        let resume = self.resume.get(&card).copied().unwrap_or(0);
        if !self.is_playing(card) {
            return resume.min(length);
        }
        let Some((_, track)) = self.track.as_mut() else { return resume };
        let position = track.position_ms().unwrap_or(resume);
        let stopped = track.stopped();
        if stopped || position >= length {
            // The header's length can be reached before the device stops: it must not play on behind "play".
            if !stopped {
                track.pause();
            }
            self.playing = false;
            self.resume.insert(card, 0);
            return 0;
        }
        self.resume.insert(card, position);
        position
    }

    /// Draws the player row of `card` when it has one: the call ended, its recording is known and the file is there.
    /// `trailing` draws what goes at the right end of the row (the card's "Klasörü aç"); it is not called when there
    /// is no row, so the caller draws it then. Returns whether the row was drawn.
    pub fn row(&mut self, ui: &mut Ui, card: &Card, l: UiLanguage, trailing: &mut dyn FnMut(&mut Ui)) -> bool {
        if self.discarded.contains(&card.id) {
            return false;
        }
        let Some(path) = card.recording.as_deref().filter(|_| card.phase == CallPhase::Ended) else { return false };
        let Some(header_length) = self.length_of(path) else { return false };
        let length = self.track_length.filter(|_| self.track.as_ref().is_some_and(|(id, _)| *id == card.id));
        let length = length.unwrap_or(header_length);
        let position = self.poll(card.id, length);
        let shown = self.dragging.filter(|(id, _)| *id == card.id).map_or(position, |(_, ms)| ms);
        let playing = self.is_playing(card.id);
        let mut action = None;
        ui.horizontal(|ui| {
            let (glyph, hint) = if playing { (PAUSE, "card.pause") } else { (PLAY, "card.play") };
            let button = egui::Button::new(RichText::new(glyph).size(15.0)).min_size(Vec2::new(30.0, 24.0));
            if ui.add(button).on_hover_text(t(l, hint)).clicked() {
                action = Some(if playing { Action::Pause } else { Action::Play });
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                trailing(ui);
                ui.label(theme::muted(format!("{} / {}", clock(shown), clock(length))).size(13.0));
                let (seek, drag) = seek_bar(ui, shown, length);
                if drag.is_some() || self.dragging.is_some_and(|(id, _)| id == card.id) {
                    self.dragging = drag.map(|ms| (card.id, ms));
                }
                if let Some(ms) = seek {
                    action = Some(Action::Seek(ms));
                }
            });
        });
        if self.failed.contains(&card.id) {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(t(l, "card.play_failed")).color(RED).size(13.5));
                if theme::button(ui, t(l, "card.open_in_player")).clicked() {
                    open_in_player(path);
                }
            });
        }
        match action {
            Some(Action::Play) => self.play(card.id, path),
            Some(Action::Pause) => self.pause(card.id),
            Some(Action::Seek(ms)) => self.seek(card.id, ms),
            None => {}
        }
        // After the click: a track opened by it counts as shown.
        if self.track.as_ref().is_some_and(|(id, _)| *id == card.id) {
            self.row_shown = true;
        }
        if self.is_playing(card.id) {
            ui.ctx().request_repaint_after(PLAYING_REPAINT);
        }
        true
    }

    /// Opens the card's recording the first time (closing another card's) and plays from where it was left.
    fn play(&mut self, card: CardId, path: &Path) {
        if self.track.as_ref().is_none_or(|(id, _)| *id != card) {
            self.stop_other();
            let Some(mut track) = (self.open)(path) else {
                self.failed.insert(card);
                return;
            };
            self.track_length = track.length_ms();
            self.track = Some((card, track));
        }
        let from = self.resume.get(&card).copied().unwrap_or(0);
        let Some((_, track)) = self.track.as_mut() else { return };
        if track.play_from(from) {
            self.playing = true;
            self.failed.remove(&card);
        } else {
            self.close();
            self.failed.insert(card);
        }
    }

    /// Pauses and remembers where.
    fn pause(&mut self, card: CardId) {
        let Some((id, track)) = self.track.as_mut() else { return };
        if *id != card {
            return;
        }
        track.pause();
        self.playing = false;
        if let Some(at) = track.position_ms() {
            self.resume.insert(card, at);
        }
    }

    /// While playing, plays from `ms`; while paused, moves the remembered position.
    fn seek(&mut self, card: CardId, ms: u64) {
        self.resume.insert(card, ms);
        if !self.is_playing(card) {
            return;
        }
        if let Some((_, track)) = self.track.as_mut()
            && !track.play_from(ms)
        {
            self.close();
            self.failed.insert(card);
        }
    }

    /// Another card's recording starts: the one open now stops (keeping its place) and closes.
    fn stop_other(&mut self) {
        if let Some((id, track)) = self.track.as_mut()
            && self.playing
            && let Some(at) = track.position_ms()
        {
            self.resume.insert(*id, at);
        }
        self.close();
    }
}

/// The seek bar over the rest of the row: the track in LINE, the played part in ACCENT and a knob. Returns the
/// position to seek to (a click, or the end of a drag) and, while a drag goes on, where the knob is.
fn seek_bar(ui: &mut Ui, position: u64, length: u64) -> (Option<u64>, Option<u64>) {
    let width = ui.available_width().max(40.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, BAR_HEIGHT), Sense::click_and_drag());
    let at = |x: f32| seek_ms(x, rect.left(), rect.width(), length);
    let pointer = response.interact_pointer_pos().map(|p| at(p.x));
    let dragging = if response.dragged() { pointer } else { None };
    let seek = if response.clicked() || response.drag_stopped() { pointer } else { None };
    let shown = dragging.unwrap_or(position);
    let frac = if length == 0 { 0.0 } else { (shown as f64 / length as f64).clamp(0.0, 1.0) as f32 };
    let (y, x) = (rect.center().y, rect.left() + frac * rect.width());
    let painter = ui.painter();
    let strip = |right: f32| Rect::from_min_max(pos2(rect.left(), y - 2.0), pos2(right, y + 2.0));
    painter.rect_filled(strip(rect.right()), CornerRadius::same(2), LINE);
    painter.rect_filled(strip(x), CornerRadius::same(2), ACCENT);
    let knob = if response.hovered() || dragging.is_some() { 6.5 } else { 5.5 };
    painter.circle_filled(pos2(x, y), knob, ACCENT);
    (seek, dragging)
}

/// The position under `x` on a bar starting at `left` and `width` wide, clamped to the recording.
pub(crate) fn seek_ms(x: f32, left: f32, width: f32, length: u64) -> u64 {
    if width <= 0.0 {
        return 0;
    }
    let frac = f64::from(((x - left) / width).clamp(0.0, 1.0));
    ((frac * length as f64).round() as u64).min(length)
}

/// `m:ss`, the way players show time.
pub(crate) fn clock(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The length of a WAV file from its header, in ms.
pub(crate) fn wav_length_ms(path: &Path) -> Option<u64> {
    let reader = match hound::WavReader::open(path) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("reading the recording's header: {e}");
            return None;
        }
    };
    let rate = u64::from(reader.spec().sample_rate);
    (rate > 0).then(|| u64::from(reader.duration()) * 1000 / rate)
}

/// Opens the recording in Windows' own player, as the list view's "Kaydı dinle" does.
fn open_in_player(path: &Path) {
    let shown = path.to_string_lossy().replace('/', "\\");
    if let Err(e) = crate::cli::open_url(&shown) {
        log::warn!("opening the recording in the system player: {e}");
    }
}

/// The app's way to open recordings: Windows MCI, nothing elsewhere (the app is Windows-only).
fn system_opener() -> Opener {
    #[cfg(windows)]
    {
        Box::new(|path| mci::Mci::open(path).map(|t| Box::new(t) as Box<dyn Track>))
    }
    #[cfg(not(windows))]
    {
        Box::new(|_| None)
    }
}

/// Windows MCI through `mciSendStringW`: the `waveaudio` device plays the PCM WAV the recorder writes.
#[cfg(windows)]
mod mci {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows_sys::Win32::Media::Multimedia::{mciGetErrorStringW, mciSendStringW};

    use super::Track;

    /// Gives every open device its own alias.
    static NEXT_ALIAS: AtomicU64 = AtomicU64::new(1);
    /// Room for any answer MCI gives to `status` (a number or a mode word) and for its error texts.
    const ANSWER_LEN: usize = 256;

    /// One open `waveaudio` device.
    pub struct Mci {
        alias: String,
    }

    impl Mci {
        /// Opens `path` with its time format in milliseconds; `None` when MCI refuses (the reason is logged).
        pub fn open(path: &Path) -> Option<Self> {
            let wide_path: Vec<u16> = path.as_os_str().encode_wide().collect();
            // The path goes in quotes; one with a quote of its own cannot be passed (Windows forbids it anyway).
            if wide_path.contains(&u16::from(b'"')) {
                log::warn!("the recording's path contains a quote; it cannot be played");
                return None;
            }
            let alias = format!("muhatap{}", NEXT_ALIAS.fetch_add(1, Ordering::Relaxed));
            let mut command: Vec<u16> = "open \"".encode_utf16().collect();
            command.extend(wide_path);
            command.extend(format!("\" type waveaudio alias {alias}").encode_utf16());
            if let Err(e) = send(command) {
                log::warn!("opening the recording: {e}");
                return None;
            }
            let device = Self { alias };
            // Dropping `device` on failure closes it again.
            device.command("set", "time format milliseconds").map(|_| device)
        }

        /// Sends `<verb> <alias> <rest>`; the answer, or `None` after logging the error.
        fn command(&self, verb: &str, rest: &str) -> Option<String> {
            let text = if rest.is_empty() {
                format!("{verb} {}", self.alias)
            } else {
                format!("{verb} {} {rest}", self.alias)
            };
            match send(text.encode_utf16().collect()) {
                Ok(answer) => Some(answer),
                Err(e) => {
                    log::warn!("playing the recording ({verb} {rest}): {e}");
                    None
                }
            }
        }

        fn status_number(&self, what: &str) -> Option<u64> {
            self.command("status", what)?.trim().parse().ok()
        }
    }

    impl Track for Mci {
        fn play_from(&mut self, ms: u64) -> bool {
            self.command("play", &format!("from {ms}")).is_some()
        }

        fn pause(&mut self) {
            let _ = self.command("pause", "");
        }

        fn position_ms(&mut self) -> Option<u64> {
            self.status_number("position")
        }

        fn stopped(&mut self) -> bool {
            // MCI answers its mode words in English on every Windows language.
            self.command("status", "mode").is_some_and(|m| m.trim() == "stopped")
        }

        fn length_ms(&mut self) -> Option<u64> {
            self.status_number("length")
        }
    }

    impl Drop for Mci {
        /// Stops the sound and frees the device.
        fn drop(&mut self) {
            let _ = self.command("close", "");
        }
    }

    /// One MCI command string (without its NUL); the answer, or MCI's own error text.
    fn send(mut command: Vec<u16>) -> Result<String, String> {
        command.push(0);
        let mut answer = [0u16; ANSWER_LEN];
        // SAFETY: `command` is NUL-terminated and outlives the call; `answer` is writable for the length given; no
        // window gets notifications (null callback handle).
        let err =
            unsafe { mciSendStringW(command.as_ptr(), answer.as_mut_ptr(), ANSWER_LEN as u32, std::ptr::null_mut()) };
        if err == 0 { Ok(from_wide(&answer)) } else { Err(error_text(err)) }
    }

    /// MCI's own text for an error code (in the system's language); for the log only.
    fn error_text(err: u32) -> String {
        let mut text = [0u16; ANSWER_LEN];
        // SAFETY: `text` is writable for the length given.
        let ok = unsafe { mciGetErrorStringW(err, text.as_mut_ptr(), ANSWER_LEN as u32) };
        if ok == 0 { format!("MCI error {err}") } else { format!("{} (MCI error {err})", from_wide(&text)) }
    }

    /// The text up to the first NUL.
    fn from_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_is_shown_as_minutes_and_seconds() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(999), "0:00");
        assert_eq!(clock(3_000), "0:03");
        assert_eq!(clock(65_400), "1:05");
        assert_eq!(clock(3_725_000), "62:05");
    }

    #[test]
    fn a_click_on_the_bar_is_a_position_in_the_recording() {
        // A 200 px bar from x = 100, a 60 s recording.
        assert_eq!(seek_ms(100.0, 100.0, 200.0, 60_000), 0);
        assert_eq!(seek_ms(200.0, 100.0, 200.0, 60_000), 30_000);
        assert_eq!(seek_ms(300.0, 100.0, 200.0, 60_000), 60_000);
        assert_eq!(seek_ms(150.0, 100.0, 200.0, 60_000), 15_000);
        // Beyond the ends (a drag past the bar) is clamped.
        assert_eq!(seek_ms(20.0, 100.0, 200.0, 60_000), 0);
        assert_eq!(seek_ms(900.0, 100.0, 200.0, 60_000), 60_000);
        assert_eq!(seek_ms(150.0, 100.0, 0.0, 60_000), 0, "a bar with no width");
    }

    #[test]
    fn the_length_comes_from_the_wav_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("call.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        for _ in 0..16_000 * 3 / 2 {
            w.write_sample(0i16).unwrap();
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
        assert_eq!(wav_length_ms(&path), Some(1_500));
        assert_eq!(wav_length_ms(&dir.path().join("gone.wav")), None);
        std::fs::write(dir.path().join("bad.wav"), b"not a wav").unwrap();
        assert_eq!(wav_length_ms(&dir.path().join("bad.wav")), None);
    }

    #[test]
    fn the_buttons_glyphs_render_with_the_apps_fonts() {
        // egui's bundled fonts alone, and with Segoe UI in front as the app sets them up.
        for app_fonts in [false, true] {
            let ctx = egui::Context::default();
            if app_fonts {
                crate::ui::theme::install_fonts(&ctx);
            }
            let _ = ctx.run(egui::RawInput::default(), |_| {});
            let font = egui::FontId::proportional(15.0);
            for glyph in [PLAY, PAUSE] {
                let c = glyph.chars().next().unwrap();
                assert!(ctx.fonts_mut(|f| f.has_glyph(&font, c)), "{glyph:?} has no glyph (app fonts: {app_fonts})");
            }
        }
    }

    /// The MCI commands against Windows itself, with a silent recording (nothing is heard). Ignored by default: it
    /// needs an audio output device, which a build machine may not have. `cargo test -- --ignored mci`
    #[cfg(windows)]
    #[test]
    #[ignore = "needs an audio output device"]
    fn mci_opens_plays_pauses_and_closes_a_recording() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kayıt dosyası.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        for _ in 0..16_000 * 3 * 2 {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
        let mut track = mci::Mci::open(&path).expect("MCI opens the recording");
        assert_eq!(track.length_ms(), Some(3_000));
        assert!(track.stopped());
        assert!(track.play_from(1_000));
        assert!(!track.stopped());
        std::thread::sleep(Duration::from_millis(300));
        let at = track.position_ms().unwrap();
        assert!((1_000..3_000).contains(&at), "{at}");
        track.pause();
        assert!(!track.stopped(), "paused is not stopped");
        drop(track);
        // Closed: the file is free again.
        std::fs::remove_file(&path).unwrap();
        assert!(mci::Mci::open(&dir.path().join("yok.wav")).is_none());
    }
}
