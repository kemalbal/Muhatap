//! Rendering of caller cards inside the always-on-top viewport. OWNER: ui agent.
//!
//! The viewport exists only while [`AppState::cards`] is not empty. Cards are stacked newest first, each with its own
//! buttons. Per-card form state (typed note, chosen chips...) lives in [`CardsUi`]; everything the user does is
//! returned as [`Command`]s.
//!
//! A finished conversation's card stays until its note is written or it is closed, also after the next call started,
//! so the stack can hold several finished cards. The newest card is always drawn full; every older finished one folds
//! to two lines (who and when, what is left to do) with "Aç" to open it, so the always-on-top window stays small.
//! A finished card plays its recording once the runtime has it ([`super::player`]).
//!
//! Typed text is never thrown away on the user's behalf: the note stays in its box until the core says it wrote that
//! very note (a failure shows in red and keeps it, also on a card that was closed and comes back for it; text typed
//! after Save stays and counts as unsaved; an empty Save never replaces a note), and "Personal number" asks first and
//! can be undone for a few seconds.

use std::collections::HashMap;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Weekday};
use eframe::egui;
use eframe::egui::{
    Color32, Context, RichText, ScrollArea, Stroke, TextEdit, Ui, Vec2, ViewportBuilder, ViewportCommand, ViewportId,
};

use super::i18n::t;
use super::list::filter_rows;
use super::player::Player;
use super::theme::{self, ACCENT, BG, BOX, GREEN, LINE, MUTED, RED, TEXT};
use crate::config::{Profile, UiLanguage};
use crate::core::{AppState, CallPhase, Card, CardId, Command, ContactView, ListSnapshot, StagedNote};
use crate::store::Direction;
use crate::stt::Speaker;

/// Width of the card window in points.
pub const CARD_WIDTH: f32 = 490.0;
/// Visible lines of the live transcript box.
const TRANSCRIPT_LINES: f32 = 7.0;
/// Longest note shown on the card before it is cut with an ellipsis.
const NOTES_MAX_CHARS: usize = 240;
/// Most contacts the picker of a card without a number lists at once.
const PICK_ROWS: usize = 5;
/// A typed text with this many digits can be used as the number itself.
const PICK_MIN_DIGITS: usize = 7;
/// How long a success message ("Note saved") stays on the card.
const SUCCESS_SHOWN: StdDuration = StdDuration::from_secs(5);
/// How long "Personal number" can be undone before it is sent.
const PERSONAL_UNDO: StdDuration = StdDuration::from_secs(10);
/// How long the form of a card that left the window is kept while its Save is not confirmed. A closed or superseded
/// card is only hidden until its note is written, and a failed write shows it again ("your text is kept"); the core
/// gives up on it 30 minutes after it was hidden and its call ended (`HIDDEN_MAX` in `core/machine.rs`). The form
/// outlives that a little, counted from the last frame that saw the card shown, a call going on, or the call just ended.
const GONE_FORM_KEPT: StdDuration = StdDuration::from_secs(35 * 60);

/// What a card shows, decided from its data.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// In the phone book only: name, number and two buttons.
    Compact,
    /// Not a contact: offer to add it.
    Unknown,
    /// A contact: fields, history, transcript and the note form.
    Known,
}

fn kind_of(card: &Card) -> Kind {
    if card.compact {
        Kind::Compact
    } else if card.contact.is_some() {
        Kind::Known
    } else {
        Kind::Unknown
    }
}

/// Typed-but-unsaved state of one card.
#[derive(Default)]
struct CardForm {
    // "Add to contacts" form
    interest: String,
    name: String,
    add_note: String,
    // picker of a card without a number (a search, not counted as unsaved input)
    pick: String,
    // note form
    outcome: String,
    note: String,
    next_call: String,
    /// The last value sent with `Command::SetDirty`.
    sent_dirty: bool,
    /// Showing "discard unsaved input?" instead of the close button.
    confirm_close: bool,
    /// The note last sent with Save and not confirmed yet: the text stays until the core says it wrote this note.
    sent: Option<SentNote>,
    /// "Add to contacts" was sent: the form clears once the card has become a contact.
    adding: bool,
    /// The card's message and when it first appeared, so a success can disappear after a few seconds.
    message_seen: Option<(String, Instant)>,
    /// Asking "this number never opens a card again; sure?" instead of showing the Personal button.
    confirm_personal: bool,
    /// "Personal" was confirmed and is sent at this moment unless Undo is pressed first.
    personal_at: Option<Instant>,
    /// The last moment the core could still bring this card back: it was shown, a call was going on, or the frame
    /// first saw that call ended (the core counts a hidden card's time from the end of its call).
    needed_at: Option<Instant>,
    /// The user opened this finished card while it is not the newest ("Aç"); otherwise it is drawn folded then.
    expanded: bool,
}

/// A Save the core has not confirmed yet.
struct SentNote {
    /// The note [`Command::SaveNote`] carried, as the core keeps and writes it.
    asked: StagedNote,
    /// The day of the Save: "tomorrow" or "+3" still in the form means the day it meant then.
    day: NaiveDate,
    /// The card shows a save failure: the note is not written, so the form still counts as unsaved input.
    failed: bool,
}

/// No outcome, note or next call.
fn blank(note: &StagedNote) -> bool {
    [&note.outcome, &note.note, &note.next_call].iter().all(|s| s.trim().is_empty())
}

impl CardForm {
    fn typed_note(&self) -> [&str; 3] {
        [&self.outcome, &self.note, &self.next_call]
    }

    /// Input the core does not hold: the "add" form, or a note form that differs from the note last sent with Save
    /// (the core keeps a sent note and writes it, also when the card is closed), or one whose save failed.
    fn unsaved(&self) -> bool {
        let filled = |fields: &[&str]| fields.iter().any(|s| !s.trim().is_empty());
        let held = self.sent.as_ref().is_some_and(|s| !s.failed && self.is_as_sent(s));
        filled(&[self.name.as_str(), self.add_note.as_str()]) || (filled(&self.typed_note()) && !held)
    }

    /// The note the form stands for, read the way Save sends it: outcome and note trimmed, the next call as an ISO
    /// date (the core reads ISO dates only). A date that does not read stays as typed, so it never equals a sent note.
    fn note_of(&self, today: NaiveDate) -> StagedNote {
        let next_call = self.next_call.trim();
        StagedNote {
            outcome: self.outcome.trim().to_string(),
            note: self.note.trim().to_string(),
            next_call: parse_next_call(next_call, today).map_or_else(|| next_call.to_string(), fmt_date),
        }
    }

    /// The form still stands for the note sent with Save: an Enter or a space typed after it, or the same day written
    /// another way, changes nothing the core writes.
    fn is_as_sent(&self, sent: &SentNote) -> bool {
        self.note_of(sent.day) == sent.asked
    }

    fn clear_note(&mut self) {
        self.outcome.clear();
        self.note.clear();
        self.next_call.clear();
    }

    /// Save: remembers what was sent, so only the core's write of this very note clears the form.
    fn send_note(&mut self, card: CardId, today: NaiveDate) -> Command {
        let asked = StagedNote {
            // Save is not offered for a date that does not read; the core gets none then.
            next_call: parse_next_call(&self.next_call, today).map(fmt_date).unwrap_or_default(),
            ..self.note_of(today)
        };
        let cmd = Command::SaveNote {
            card,
            outcome: asked.outcome.clone(),
            note: asked.note.clone(),
            next_call: asked.next_call.clone(),
        };
        self.sent = Some(SentNote { asked, day: today, failed: false });
        cmd
    }

    /// Save would put an empty note in place of one the core holds or wrote. It is not offered then, so a slip (or a
    /// form cleared by hand) never wipes a note; another text replaces it.
    fn save_would_erase(&self, card: &Card, today: NaiveDate) -> bool {
        let held =
            self.sent.as_ref().is_some_and(|s| !blank(&s.asked)) || card.saved_note.as_ref().is_some_and(|n| !blank(n));
        held && blank(&self.note_of(today))
    }

    /// Close after "discard unsaved input?": what was typed goes, but a note given with Save comes back as it was
    /// sent, because the core keeps and writes that one (and shows the card again if the write fails).
    fn discard_unsaved(&mut self) {
        self.name.clear();
        self.add_note.clear();
        self.interest.clear();
        match &self.sent {
            Some(sent) => {
                let StagedNote { outcome, note, next_call } = sent.asked.clone();
                (self.outcome, self.note, self.next_call) = (outcome, note, next_call);
            }
            None => self.clear_note(),
        }
        self.confirm_close = false;
    }

    /// Takes in what the core answered: the write of the sent note clears the form (unless the user typed on after
    /// Save, which then stays as unsaved input), a new message starts its timer.
    fn acknowledge(&mut self, card: &Card, now: Instant) {
        let failed = card.message.as_deref().and_then(failure_key).is_some();
        if let Some(sent) = &mut self.sent {
            sent.failed = failed;
        }
        // `saved_note` is the note of the row the core wrote, so the write of an earlier Save does not count.
        if let Some(sent) = self.sent.take_if(|s| !failed && card.saved_note.as_ref() == Some(&s.asked)) {
            if self.is_as_sent(&sent) {
                self.clear_note();
            }
            self.message_seen = card.message.clone().map(|m| (m, now));
        }
        if self.adding && card.contact.is_some() {
            self.name.clear();
            self.add_note.clear();
            self.interest.clear();
            self.adding = false;
        }
        if card.message.as_ref() != self.message_seen.as_ref().map(|(m, _)| m) {
            self.message_seen = card.message.clone().map(|m| (m, now));
        }
    }
}

/// Settings the card renderer needs from the app.
pub struct CardEnv<'a> {
    pub lang: UiLanguage,
    pub profile: &'a Profile,
    /// Size of the primary monitor in points, when known.
    pub monitor: Option<Vec2>,
}

/// UI state of the card window.
#[derive(Default)]
pub struct CardsUi {
    forms: HashMap<CardId, CardForm>,
    /// Height most recently requested from the window manager.
    applied_height: f32,
    /// A call was going on at the last [`CardsUi::prune`]. With every card hidden nothing repaints on a timer, so
    /// the last frame during a call can be long before its end; the frame that sees it ended restarts the clock.
    was_busy: bool,
    /// Plays the recordings of finished calls; at most one is open.
    player: Player,
}

impl CardsUi {
    /// Card window state whose player opens recordings with `open` (tests pass a fake track).
    #[cfg(test)]
    pub(crate) fn with_opener(open: super::player::Opener) -> Self {
        Self { player: Player::with_opener(open), ..Self::default() }
    }

    /// Shows (or keeps showing) the card viewport. Does nothing when there are no cards, which closes the window.
    pub fn show(&mut self, ctx: &Context, state: &AppState, env: &CardEnv, out: &mut Vec<Command>) {
        self.prune(state, Instant::now());
        if state.cards.is_empty() {
            self.applied_height = 0.0;
            return;
        }
        let monitor = env.monitor.unwrap_or(Vec2::new(1920.0, 1080.0));
        let max_height = (monitor.y - 90.0).max(300.0);
        let start_height = if self.applied_height > 0.0 { self.applied_height } else { 420.0 };
        let builder = ViewportBuilder::default()
            .with_title("Muhatap")
            .with_inner_size([CARD_WIDTH, start_height])
            .with_position([((monitor.x - CARD_WIDTH) / 2.0).max(0.0), 6.0])
            .with_always_on_top()
            .with_taskbar(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_active(false);

        ctx.show_viewport_immediate(ViewportId::from_hash_of("muhatap-cards"), builder, |ctx, class| {
            let mut render = |ui: &mut Ui| {
                let height = self.cards_ui(ui, state, env, out, max_height);
                self.fit_height(ui.ctx(), height, max_height);
            };
            if class == egui::ViewportClass::Embedded {
                egui::Window::new("Muhatap").resizable(false).show(ctx, |ui| render(ui));
            } else {
                // Alt+F4 must not kill the cards; they close with their own buttons.
                if ctx.input(|i| i.viewport().close_requested()) {
                    ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                }
                let frame = egui::Frame::new().fill(BG).stroke(Stroke::new(1.0_f32, LINE));
                egui::CentralPanel::default().frame(frame).show(ctx, |ui| render(ui));
                if state.cards.iter().any(|c| c.phase != CallPhase::Ended) {
                    ctx.request_repaint_after(std::time::Duration::from_millis(500));
                }
            }
        });
    }

    /// Drops the forms of cards that are gone, except one whose Save the core has not confirmed: that card is only
    /// hidden until its note is written, and comes back with the text still in its form when the write fails. Such a
    /// form goes [`GONE_FORM_KEPT`] after the core could last have brought the card back. A recording whose card is
    /// gone stops playing.
    fn prune(&mut self, state: &AppState, now: Instant) {
        self.player.prune(&state.cards);
        let busy = state.call_in_progress || self.was_busy;
        self.forms.retain(|id, form| {
            let shown = state.cards.iter().any(|c| c.id == *id);
            if shown || busy {
                form.needed_at = Some(now);
            }
            // A form made in the last frame was shown then.
            let needed_at = *form.needed_at.get_or_insert(now);
            shown || form.sent.is_some() && now.saturating_duration_since(needed_at) < GONE_FORM_KEPT
        });
        self.was_busy = state.call_in_progress;
    }

    /// Resizes the window to its content (once the difference is visible).
    fn fit_height(&mut self, ctx: &Context, content: f32, max_height: f32) {
        let wanted = (content + 2.0).clamp(80.0, max_height).round();
        if (wanted - self.applied_height).abs() > 1.5 {
            self.applied_height = wanted;
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(CARD_WIDTH, wanted)));
            ctx.request_repaint();
        }
    }

    /// Draws all cards, newest first; returns the content height. The newest card is always full. An older finished
    /// card is folded unless the user opened it or a "Personal" is pending on it; an older one whose call goes on
    /// (call waiting) is always full.
    fn cards_ui(
        &mut self,
        ui: &mut Ui,
        state: &AppState,
        env: &CardEnv,
        out: &mut Vec<Command>,
        max_height: f32,
    ) -> f32 {
        // Dragging the empty background moves the borderless window.
        let drag = ui.interact(ui.max_rect(), ui.id().with("drag"), egui::Sense::drag());
        if drag.drag_started() {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
        let mut height = 0.0;
        self.player.begin_frame();
        ScrollArea::vertical().max_height(max_height).auto_shrink([false, true]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (n, card) in state.cards.iter().rev().enumerate() {
                if n > 0 {
                    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), egui::Sense::hover());
                    ui.painter().rect_filled(r, 0.0, LINE);
                }
                let form = self.forms.entry(card.id).or_default();
                let player = &mut self.player;
                let older_ended = n > 0 && card.phase == CallPhase::Ended;
                // A confirmed "Personal" keeps its countdown and Undo in view until it is sent (at most PERSONAL_UNDO).
                let foldable = older_ended && form.personal_at.is_none();
                egui::Frame::new().inner_margin(egui::Margin::symmetric(16, 14)).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui.set_width(ui.available_width());
                    if foldable && !form.expanded {
                        folded_ui(ui, card, form, env.lang, out);
                    } else {
                        let mut draw = Draw { list: &state.list, env, player, foldable };
                        card_ui(ui, card, form, &mut draw, out);
                    }
                });
            }
            height = ui.min_rect().height();
        });
        // A card marked personal has its recording deleted by the runtime right after this frame's commands go out;
        // an open device would keep the file, so it closes here first (the commands leave only after this returns).
        for c in out.iter() {
            if let Command::MarkPersonal { card } = c {
                self.player.discard(*card);
            }
        }
        // A recording whose card was folded under a newer call does not play on unseen.
        self.player.end_frame();
        height
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// One card

/// What drawing a full card needs besides the card, its form and the commands it sends.
struct Draw<'a> {
    list: &'a ListSnapshot,
    env: &'a CardEnv<'a>,
    player: &'a mut Player,
    /// An older finished card the user opened (and no "Personal" pending on it): it offers to fold again.
    foldable: bool,
}

/// The work every card does each frame, whether it is drawn full or folded: take in what the core answered and send a
/// "Personal" whose undo time is over, then `draw`, then tell the core whether the card holds unsaved input. Both ways
/// of drawing go through here, so a folded card still confirms saves, runs the Personal undo timer and reports its
/// dirty state.
fn with_bookkeeping(
    card: &Card,
    form: &mut CardForm,
    out: &mut Vec<Command>,
    draw: impl FnOnce(&mut CardForm, &mut Vec<Command>, Instant),
) {
    let now = Instant::now();
    form.acknowledge(card, now);
    personal_due(card, form, now, out);
    draw(form, out, now);
    sync_dirty(card, form, out);
}

fn card_ui(ui: &mut Ui, card: &Card, form: &mut CardForm, d: &mut Draw, out: &mut Vec<Command>) {
    let env = d.env;
    let l = env.lang;
    let kind = kind_of(card);
    with_bookkeeping(card, form, out, |form, out, now| {
        status_line(ui, card, l, d.foldable.then_some(&mut form.expanded));
        title(ui, card, kind, l);

        if kind == Kind::Unknown && card.phone_book_name.is_none() && !card.number.is_empty() {
            ui.label(theme::muted(t(l, "card.not_contact")));
        }
        if let Some(c) = &card.contact {
            contact_fields(ui, c, l);
        }
        if kind != Kind::Compact {
            recent_calls(ui, card, l);
            transcript_box(ui, card, env);
            transcript_footer(ui, card, l, d.player);
        }
        match kind {
            Kind::Known if card.phase != CallPhase::Ringing => note_form(ui, card, form, d.list.has_date, env, out),
            Kind::Unknown if card.number.is_empty() => pick_form(ui, card, form, d.list, l, out),
            Kind::Unknown => add_form(ui, card, form, env, out),
            _ => {}
        }
        message_line(ui, card, form, l, now);
        button_row(ui, card, form, kind, l, out);
    });
}

/// An older finished card, folded: who and when on the first line, what is left to do on it on the second, and "Aç"
/// on the right to open it again.
fn folded_ui(ui: &mut Ui, card: &Card, form: &mut CardForm, l: UiLanguage, out: &mut Vec<Command>) {
    with_bookkeeping(card, form, out, |form, _, _| {
        let (state, color) = folded_state(card, form, l);
        let mut when = format!("\u{b7}  {}", card.started.format("%H:%M"));
        if let Some(d) = card.duration_sec.filter(|d| *d > 0) {
            when = format!("{when}  \u{b7}  {}", duration_text(d, l));
        }
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::bold(shown_name(card).unwrap_or(shown_number(card, l))).size(17.0));
                        ui.label(theme::muted(when));
                    });
                    ui.add(egui::Label::new(RichText::new(state).color(color).size(13.5)).wrap());
                });
            },
            |ui| {
                if theme::button(ui, t(l, "card.unfold")).clicked() {
                    form.expanded = true;
                }
            },
        );
        if form.personal_at.is_some() {
            // A safeguard: a card with a pending Personal is drawn full, but its undo time would run on here too.
            ui.ctx().request_repaint_after(StdDuration::from_millis(250));
        }
    });
}

/// The second line of a folded card, the first that applies: a pending "Personal" (a card with one is drawn full, so
/// this is a safeguard), a failed save (the same red sentence as on the full card), input not saved yet, a saved
/// note, or nothing entered.
fn folded_state(card: &Card, form: &CardForm, l: UiLanguage) -> (&'static str, Color32) {
    if form.personal_at.is_some() {
        (t(l, "card.personal_pending"), ACCENT)
    } else if let Some(key) = card.message.as_deref().and_then(failure_key) {
        (t(l, key), RED)
    } else if form.unsaved() {
        (t(l, "card.fold_unsaved"), ACCENT)
    } else if card.note_saved {
        (t(l, "card.fold_saved"), MUTED)
    } else {
        (t(l, "card.fold_no_details"), MUTED)
    }
}

/// The core's answer: a failure in red as a plain sentence (until it is fixed), a success in green for a few seconds.
fn message_line(ui: &mut Ui, card: &Card, form: &CardForm, l: UiLanguage, now: Instant) {
    let Some(msg) = &card.message else { return };
    if let Some(key) = failure_key(msg) {
        ui.add(egui::Label::new(RichText::new(t(l, key)).color(RED).size(13.5)).wrap());
        return;
    }
    let shown = form.message_seen.as_ref().map_or(StdDuration::ZERO, |(_, at)| now.saturating_duration_since(*at));
    if shown < SUCCESS_SHOWN {
        ui.label(RichText::new(msg).color(GREEN).size(13.5));
        ui.ctx().request_repaint_after(SUCCESS_SHOWN - shown);
    }
}

/// Which plain sentence explains a failure the core put on the card (`None` for a success). The core writes a failed
/// save as "Could not save: <plain reason>" in the interface language ([`crate::core::save_failure`] reads the reason
/// back); the technical detail is in the log.
fn failure_key(msg: &str) -> Option<&'static str> {
    use crate::core::SaveFailure;
    if let Some(why) = crate::core::save_failure(msg) {
        return Some(match why {
            SaveFailure::FileBusy => "card.save_locked",
            SaveFailure::FolderNotWritable => "card.save_folder",
            SaveFailure::CannotEncode => "card.save_char",
            SaveFailure::CallsHeaderBroken => "card.save_calls_header",
            // Another program is saving the file right now: saving again in a moment helps.
            SaveFailure::FileLocked | SaveFailure::Other => "card.save_failed",
        });
    }
    let m = msg.to_lowercase();
    let starts = |words: &[&str]| words.iter().any(|w| m.starts_with(w));
    if starts(&["tarih yyyy", "the date must"]) {
        Some("card.date_bad")
    } else if starts(&["numara gizli", "the number is hidden"]) {
        Some("card.save_hidden")
    } else {
        None
    }
}

/// "Incoming - talking 02:14 - reached", in amber while the call is live and muted afterwards. With `expanded` (an
/// older finished card the user opened) a small "Küçült" at the right folds the card again.
fn status_line(ui: &mut Ui, card: &Card, l: UiLanguage, expanded: Option<&mut bool>) {
    let color = if card.phase == CallPhase::Ended { MUTED } else { ACCENT };
    let text = theme::bold(status_parts(card, l, Local::now()).join("  \u{b7}  ")).color(color).size(13.5);
    let Some(expanded) = expanded else {
        ui.label(text);
        return;
    };
    // The text wraps in the room left of the button, as it does on a card without one.
    egui::Sides::new().shrink_left().wrap().show(
        ui,
        |ui| {
            ui.label(text);
        },
        |ui| {
            if ui.small_button(t(l, "card.fold")).clicked() {
                *expanded = false;
            }
        },
    );
}

fn status_parts(card: &Card, l: UiLanguage, now: DateTime<Local>) -> Vec<String> {
    let dir = match card.direction {
        _ if card.direction_unknown => t(l, "card.call"),
        Direction::Incoming => t(l, "card.incoming"),
        Direction::Outgoing => t(l, "card.outgoing"),
    };
    let mut parts = vec![dir.to_string()];
    match card.phase {
        CallPhase::Ringing => parts.push(t(l, "card.ringing").into()),
        CallPhase::Active => {
            // An outgoing call is reported when it is dialled, and only the call log tells later whether anyone
            // answered: until then the card says the call is on (not "talking"), timed from the dial.
            let (key, since) = match card.reached {
                None => ("card.calling", Some(card.started)),
                Some(_) => ("card.talking", card.answered_at),
            };
            let secs = since.map(|a| (now - a).num_seconds().max(0)).unwrap_or(0);
            parts.push(t(l, key).into());
            parts.push(format!("{:02}:{:02}", secs / 60, secs % 60));
        }
        CallPhase::Ended => {
            let mut s = t(l, "card.ended").to_string();
            if let Some(d) = card.duration_sec.filter(|d| *d > 0) {
                s = format!("{s}, {}", duration_text(d, l));
            }
            parts.push(s);
        }
    }
    if card.phase == CallPhase::Ended {
        match card.reached {
            Some(true) => parts.push(t(l, "card.reached").into()),
            Some(false) => parts.push(t(l, "card.not_reached").into()),
            None => {}
        }
    }
    parts
}

/// The number as the card shows it, or why there is none.
fn shown_number(card: &Card, l: UiLanguage) -> &str {
    match card.display_number.as_str() {
        "" if card.number_unknown => t(l, "card.number_unknown"),
        "" => t(l, "card.hidden_number"),
        shown => shown,
    }
}

/// The name the caller is known by: the contact's, else the phone book's.
fn shown_name(card: &Card) -> Option<&str> {
    card.contact.as_ref().map(|c| c.name.as_str()).filter(|n| !n.is_empty()).or(card.phone_book_name.as_deref())
}

fn title(ui: &mut Ui, card: &Card, kind: Kind, l: UiLanguage) {
    let number = shown_number(card, l);
    match shown_name(card) {
        Some(name) => {
            ui.label(theme::bold(name).size(if kind == Kind::Compact { 20.0 } else { 25.0 }));
            let mut line = number.to_string();
            if kind != Kind::Known {
                line = format!("{line}  \u{b7}  {}", t(l, "card.not_contact_short"));
            }
            ui.label(theme::muted(line));
            if let Some(contact) = &card.contact {
                if let Some(event) = &contact.last_contact {
                    ui.label(theme::muted(event.line(l, Local::now().date_naive())).size(13.0));
                }
                if let Some(reason) = &contact.reason {
                    ui.label(theme::muted(reason.reason_text(l)).size(13.0));
                }
            }
        }
        None => {
            ui.label(theme::bold(number).size(25.0));
        }
    }
}

fn contact_fields(ui: &mut Ui, c: &ContactView, l: UiLanguage) {
    if !c.next_step.is_empty() {
        ui.label(theme::bold(format!("{}: {}", t(l, "card.next_step"), c.next_step)).color(ACCENT));
    }
    if !c.notes.is_empty() {
        ui.label(truncate(&c.notes, NOTES_MAX_CHARS));
    }
    let mut fields: Vec<String> = Vec::new();
    if !c.status.is_empty() {
        fields.push(format!("{}: {}", t(l, "card.status"), c.status));
    }
    fields.extend(c.extra.iter().map(|(k, v)| format!("{k}: {v}")));
    if !fields.is_empty() {
        ui.label(theme::muted(fields.join("   ")).size(13.5));
    }
}

fn recent_calls(ui: &mut Ui, card: &Card, l: UiLanguage) {
    if card.recent_calls.is_empty() {
        return;
    }
    ui.label(theme::hint(t(l, "card.recent")));
    for call in card.recent_calls.iter().take(4) {
        let dir = match call.direction {
            Direction::Incoming => t(l, "card.in_short"),
            Direction::Outgoing => t(l, "card.out_short"),
        };
        let mut line = format!("{}  {}", call.time, dir);
        if let Some(d) = call.duration_sec.filter(|d| *d > 0) {
            line = format!("{line}  {}", duration_text(d, l));
        }
        for extra in [&call.outcome, &call.note] {
            if !extra.is_empty() {
                line = format!("{line}  \u{b7}  {}", truncate(extra, 70));
            }
        }
        ui.label(theme::muted(line).size(13.5));
    }
}

/// The live transcript: about seven lines, sticks to the bottom; "me" muted, "them" in the normal text colour.
fn transcript_box(ui: &mut Ui, card: &Card, env: &CardEnv) {
    let l = env.lang;
    let live = &card.live;
    if !(live.running || !live.lines.is_empty() || !live.status.is_empty()) {
        return;
    }
    let mut head = t(l, "card.live").to_string();
    if !live.status.is_empty() {
        head = format!("{head}  \u{b7}  {}", live_status(l, &live.status));
    } else if card.phase == CallPhase::Ended {
        head = format!("{head}  \u{b7}  {}", t(l, "card.live_done"));
    }
    ui.label(theme::bold(head).color(MUTED).size(13.0));
    if live.lines.is_empty() {
        return;
    }
    let me = t(l, "card.me");
    let line_height = ui.text_style_height(&egui::TextStyle::Body) + 3.0;
    egui::Frame::new().fill(BOX).corner_radius(theme::radius()).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ScrollArea::vertical()
            .id_salt(("live", card.id))
            .max_height(line_height * TRANSCRIPT_LINES)
            .auto_shrink([false, true])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                for (who, text) in &live.lines {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        match who {
                            Speaker::Me => {
                                ui.label(theme::bold(format!("{me}:")).color(MUTED));
                                ui.label(RichText::new(text).color(MUTED));
                            }
                            Speaker::Them => {
                                ui.label(theme::bold(format!("{}:", t(l, "card.them"))).color(TEXT));
                                ui.label(RichText::new(text).color(TEXT));
                            }
                        }
                    });
                }
            });
    });
}

/// After-call status, the recording's player with "Klasörü aç" next to it, and the summary.
fn transcript_footer(ui: &mut Ui, card: &Card, l: UiLanguage, player: &mut Player) {
    if !card.transcript_status.is_empty() {
        ui.label(theme::hint(&card.transcript_status));
    }
    let mut folder_button = |ui: &mut Ui| {
        if let Some(folder) = card.archive.as_ref()
            && ui.small_button(t(l, "card.open_folder")).clicked()
        {
            open_folder(folder);
        }
    };
    if !player.row(ui, card, l, &mut folder_button) {
        folder_button(ui);
    }
    if let Some(summary) = card.summary.as_ref().filter(|s| !s.is_empty()) {
        ui.label(theme::section(t(l, "card.summary")));
        ui.label(summary);
    }
}

/// Opens the call's archive folder in the file manager.
pub(crate) fn open_folder(folder: &std::path::Path) {
    // Explorer does not understand forward slashes, and the data folder path may mix both kinds.
    let path = folder.to_string_lossy().replace('/', "\\");
    let mut cmd = std::process::Command::new("explorer");
    cmd.arg(path);
    crate::hide_console(&mut cmd);
    if let Err(e) = cmd.spawn() {
        log::warn!("opening {}: {e}", folder.display());
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Forms

/// Unknown number: interest chips, name, short note.
fn add_form(ui: &mut Ui, card: &Card, form: &mut CardForm, env: &CardEnv, out: &mut Vec<Command>) {
    let l = env.lang;
    ui.add_space(4.0);
    ui.label(theme::section(t(l, "card.add_title")));
    chip_row(ui, &env.profile.interests, &mut form.interest);
    ui.label(theme::hint(t(l, "card.name_optional")));
    ui.add(TextEdit::singleline(&mut form.name).desired_width(f32::INFINITY).margin(egui::Margin::symmetric(8, 6)));
    ui.label(theme::hint(t(l, "card.short_note")));
    ui.add(TextEdit::multiline(&mut form.add_note).desired_rows(2).desired_width(f32::INFINITY));
    if theme::primary_button(ui, t(l, "card.add")).clicked() {
        out.push(Command::AddContact {
            card: card.id,
            name: form.name.trim().to_string(),
            interest: form.interest.clone(),
            note: form.add_note.trim().to_string(),
        });
        form.adding = true;
    }
}

/// No number (hidden, or not readable): the user finds the contact in the list or types the number.
fn pick_form(
    ui: &mut Ui,
    card: &Card,
    form: &mut CardForm,
    list: &ListSnapshot,
    l: UiLanguage,
    out: &mut Vec<Command>,
) {
    ui.add_space(4.0);
    ui.label(theme::section(t(l, "card.pick_title")));
    ui.add(
        TextEdit::singleline(&mut form.pick)
            .hint_text(theme::muted(t(l, "card.pick_hint")))
            .desired_width(f32::INFINITY)
            .margin(egui::Margin::symmetric(8, 6)),
    );
    let query = form.pick.trim().to_string();
    if query.is_empty() {
        return;
    }
    let digits = |s: &str| s.chars().filter(char::is_ascii_digit).count();
    let rows: Vec<_> = filter_rows(&list.rows, &query, "", false, "")
        .into_iter()
        .map(|i| &list.rows[i].summary)
        .filter(|s| digits(&s.phone) >= PICK_MIN_DIGITS)
        .take(PICK_ROWS)
        .collect();
    let mut picked = None;
    for s in &rows {
        let label = if s.name.trim().is_empty() { s.phone.clone() } else { format!("{}  \u{b7}  {}", s.name, s.phone) };
        if theme::button(ui, &label).clicked() {
            picked = Some(s.phone.clone());
        }
    }
    if rows.is_empty() {
        ui.label(theme::hint(t(l, "card.pick_none")));
    }
    if digits(&query) >= PICK_MIN_DIGITS
        && theme::button(ui, &format!("{} {query}", t(l, "card.pick_number"))).clicked()
    {
        picked = Some(query);
    }
    if let Some(number) = picked {
        out.push(Command::PickNumber { card: card.id, number });
        form.pick.clear();
    }
}

/// After the call starts: outcome chips, note, next-call date, Save. `has_date`: the contact list has a next-call
/// date column (otherwise the date only goes into the call log, and the card says so).
fn note_form(ui: &mut Ui, card: &Card, form: &mut CardForm, has_date: bool, env: &CardEnv, out: &mut Vec<Command>) {
    let l = env.lang;
    ui.add_space(4.0);
    ui.label(theme::section(t(l, "card.outcome")));
    ui.label(theme::hint(t(l, outcome_hint(card.reached))));
    // Until the call log decides (an outgoing call), the likely list: the talk's outcomes while the call is on.
    let reached = card.reached.unwrap_or(card.phase == CallPhase::Active);
    let outcomes = if reached { &env.profile.outcomes_reached } else { &env.profile.outcomes_not_reached };
    chip_row(ui, outcomes, &mut form.outcome);

    ui.label(theme::hint(t(l, "card.note")));
    ui.add(TextEdit::multiline(&mut form.note).desired_rows(3).desired_width(f32::INFINITY));

    let today = Local::now().date_naive();
    let parsed = parse_next_call(&form.next_call, today);
    let typed = !form.next_call.trim().is_empty();
    let needs_date = env.profile.needs_date(&form.outcome);
    let date_ok = if typed { parsed.is_some() } else { !needs_date };
    ui.horizontal_wrapped(|ui| {
        ui.label(theme::hint(t(l, "card.next_call")));
        // Fits the 150-point field; "tomorrow" is the button next to it, and the hover text lists every form.
        let hint = format!("{}  \u{b7}  +3", fmt_day(today));
        ui.add(
            TextEdit::singleline(&mut form.next_call)
                .hint_text(theme::muted(hint))
                .desired_width(150.0)
                .text_color(if date_ok { TEXT } else { RED }),
        )
        .on_hover_text(date_forms(l, today));
        if theme::button(ui, t(l, "card.tomorrow")).clicked() {
            form.next_call = fmt_date(today + Duration::days(1));
        }
        if theme::button(ui, t(l, "card.friday")).clicked() {
            form.next_call = fmt_date(next_friday(today));
        }
        if theme::button(ui, t(l, "card.week")).clicked() {
            form.next_call = fmt_date(today + Duration::days(7));
        }
    });
    match parsed {
        _ if !date_ok => {
            let message = if typed { date_forms(l, today) } else { t(l, "card.date_required").to_string() };
            ui.label(RichText::new(message).color(RED).size(13.0));
        }
        Some(date) => {
            // Read back how the date was understood ("Cuma 5.12.2026"), and where it goes without a date column.
            ui.label(theme::hint(format!("{} {}", weekday_name(l, date), fmt_day(date))));
            if !has_date {
                ui.label(theme::hint(t(l, "card.no_date_column")));
            }
        }
        None => {}
    }
    ui.horizontal(|ui| {
        let save = egui::Button::new(theme::bold(t(l, "card.save")).color(theme::ON_ACCENT)).fill(ACCENT);
        if ui.add_enabled(date_ok && !form.save_would_erase(card, today), save).clicked() {
            out.push(form.send_note(card.id, today));
        }
    });
}

/// What the outcome hint says the call is recorded as. An outgoing call is not known to be reached until the call log
/// gives its duration, so the hint does not claim either.
fn outcome_hint(reached: Option<bool>) -> &'static str {
    match reached {
        Some(true) => "card.outcome_hint_reached",
        Some(false) => "card.outcome_hint_not_reached",
        None => "card.outcome_hint_unknown",
    }
}

/// A wrapping row of single-select chips; clicking the selected chip clears it.
fn chip_row(ui: &mut Ui, options: &[String], selected: &mut String) {
    ui.horizontal_wrapped(|ui| {
        for opt in shown_chips(options, selected) {
            if theme::chip(ui, &opt, *selected == opt).clicked() {
                *selected = if *selected == opt { String::new() } else { opt };
            }
        }
    });
}

/// The chips of a row: the options, and the current pick when it is not one of them (the list changed under it, as
/// when an outgoing call turns out not reached), so a pick is never saved without being seen and can be undone.
fn shown_chips(options: &[String], selected: &str) -> Vec<String> {
    let mut chips = options.to_vec();
    if !selected.is_empty() && !options.iter().any(|o| o == selected) {
        chips.push(selected.to_string());
    }
    chips
}

/// "Personal number": asks first, then waits [`PERSONAL_UNDO`] with an Undo button before it is sent, because the
/// number then never opens a card again and its calls are not transcribed.
fn personal_row(ui: &mut Ui, card: &Card, form: &mut CardForm, l: UiLanguage, now: Instant) {
    if let Some(at) = form.personal_at {
        let left = at.saturating_duration_since(now).as_secs() + 1;
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("{} ({left} {})", t(l, "card.personal_pending"), t(l, "unit.sec"))).color(ACCENT),
            );
            if theme::button(ui, t(l, "card.undo")).clicked() {
                form.personal_at = None;
            }
        });
        ui.ctx().request_repaint_after(StdDuration::from_millis(250));
    } else if form.confirm_personal {
        ui.add(egui::Label::new(RichText::new(t(l, "card.personal_confirm")).color(ACCENT)).wrap());
        ui.horizontal_wrapped(|ui| {
            if theme::button(ui, t(l, "card.personal_yes")).clicked() {
                form.confirm_personal = false;
                form.personal_at = Some(now + PERSONAL_UNDO);
            }
            if theme::button(ui, t(l, "card.keep")).clicked() {
                form.confirm_personal = false;
            }
        });
    } else if !card.number.is_empty() {
        // A card without a number cannot be marked personal.
        let hint = t(l, "card.personal_hint");
        if theme::button(ui, t(l, "card.personal")).on_hover_text(hint).clicked() {
            form.confirm_personal = true;
        }
    }
}

/// Sends a confirmed "Personal number" once its undo time is over.
fn personal_due(card: &Card, form: &mut CardForm, now: Instant, out: &mut Vec<Command>) {
    if form.personal_at.is_some_and(|at| now >= at) {
        form.personal_at = None;
        out.push(Command::MarkPersonal { card: card.id });
    }
}

/// Bottom row: the primary action, "Personal number" for unknown numbers, and Close (with confirmation when dirty).
fn button_row(ui: &mut Ui, card: &Card, form: &mut CardForm, kind: Kind, l: UiLanguage, out: &mut Vec<Command>) {
    ui.add_space(2.0);
    if kind != Kind::Known {
        personal_row(ui, card, form, l, Instant::now());
    }
    ui.horizontal_wrapped(|ui| {
        if kind == Kind::Compact && theme::primary_button(ui, t(l, "card.add")).clicked() {
            out.push(Command::Expand { card: card.id });
        }
        // Closing during the undo time does what was confirmed.
        if form.personal_at.is_some() && theme::button(ui, t(l, "card.close")).clicked() {
            form.personal_at = None;
            out.push(Command::MarkPersonal { card: card.id });
            out.push(Command::CloseCard { card: card.id });
            return;
        }
        if form.personal_at.is_some() {
            return;
        }
        let dirty = card.dirty || form.unsaved();
        if form.confirm_close && dirty {
            ui.label(RichText::new(t(l, "card.discard_q")).color(ACCENT));
            if theme::button(ui, t(l, "card.discard")).clicked() {
                form.discard_unsaved();
                out.push(Command::CloseCard { card: card.id });
            }
            if theme::button(ui, t(l, "card.keep")).clicked() {
                form.confirm_close = false;
            }
        } else if theme::button(ui, t(l, "card.close")).clicked() {
            if dirty {
                form.confirm_close = true;
            } else {
                out.push(Command::CloseCard { card: card.id });
            }
        }
    });
}

/// Tells the core whether the card holds unsaved input or a pending "Personal" (it must not close such a card). A
/// Save makes the core treat the card as clean, so text typed after it is reported again here.
fn sync_dirty(card: &Card, form: &mut CardForm, out: &mut Vec<Command>) {
    let dirty = form.unsaved() || form.personal_at.is_some();
    if dirty != form.sent_dirty {
        form.sent_dirty = dirty;
        out.push(Command::SetDirty { card: card.id, dirty });
    }
    if !dirty {
        form.confirm_close = false;
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Small helpers

pub(crate) fn fmt_date(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

/// The way dates are written in Turkey: 5.12.2026.
fn fmt_day(d: NaiveDate) -> String {
    format!("{}.{}.{}", d.day(), d.month(), d.year())
}

/// The accepted date forms, shown with today's date so the example never looks out of date.
fn date_forms(l: UiLanguage, today: NaiveDate) -> String {
    t(l, "card.date_format")
        .replace("{dmy}", &fmt_day(today))
        .replace("{slash}", &format!("{}/{}/{}", today.day(), today.month(), today.year()))
        .replace("{iso}", &fmt_date(today))
}

fn weekday_name(l: UiLanguage, d: NaiveDate) -> &'static str {
    let key = match d.weekday() {
        Weekday::Mon => "day.mon",
        Weekday::Tue => "day.tue",
        Weekday::Wed => "day.wed",
        Weekday::Thu => "day.thu",
        Weekday::Fri => "day.fri",
        Weekday::Sat => "day.sat",
        Weekday::Sun => "day.sun",
    };
    t(l, key)
}

/// Reads the next-call date the way people type it: `5.12.2026`, `5/12/2026`, `2026-12-05`, `5.12` (the next such
/// day), "yarın"/"tomorrow", "bugün"/"today" and `+3` (days from today). `None` when it is not a date.
pub(crate) fn parse_next_call(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    let s = text.trim().trim_end_matches('.');
    let lower = s.to_lowercase();
    match lower.as_str() {
        "" => return None,
        "yarın" | "yarin" | "tomorrow" => return Some(today + Duration::days(1)),
        "bugün" | "bugun" | "today" => return Some(today),
        _ => {}
    }
    if let Some(days) = lower.strip_prefix('+') {
        let days: i64 = days.trim().parse().ok()?;
        return (0..=3650).contains(&days).then(|| today + Duration::days(days));
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(d);
    }
    let num = |p: &str| p.trim().parse::<u32>().ok();
    match s.split(['.', '/']).collect::<Vec<_>>().as_slice() {
        [d, m, y] => {
            let y = num(y)?;
            let y = if y < 100 { 2000 + y } else { y };
            NaiveDate::from_ymd_opt(i32::try_from(y).ok()?, num(m)?, num(d)?)
        }
        [d, m] => {
            let (d, m) = (num(d)?, num(m)?);
            let this_year = NaiveDate::from_ymd_opt(today.year(), m, d)?;
            if this_year < today { NaiveDate::from_ymd_opt(today.year() + 1, m, d) } else { Some(this_year) }
        }
        _ => None,
    }
}

/// The coming Friday; on a Friday itself, the Friday a week later.
fn next_friday(today: NaiveDate) -> NaiveDate {
    let ahead = (Weekday::Fri.num_days_from_monday() + 7 - today.weekday().num_days_from_monday()) % 7;
    today + Duration::days(if ahead == 0 { 7 } else { i64::from(ahead) })
}

pub(crate) fn duration_text(sec: u32, l: UiLanguage) -> String {
    let (m, s) = (sec / 60, sec % 60);
    match (l, m) {
        (UiLanguage::Tr, 0) => format!("{s} sn"),
        (UiLanguage::Tr, _) => format!("{m} dk {s} sn"),
        (UiLanguage::En, 0) => format!("{s} s"),
        (UiLanguage::En, _) => format!("{m} min {s} s"),
    }
}

/// Cuts `s` to `max` characters with an ellipsis, on a character boundary.
fn truncate(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{}\u{2026}", cut.trim_end())
}

/// The live session reports its state in English; show it in the UI language.
fn live_status(l: UiLanguage, status: &str) -> String {
    if l == UiLanguage::En {
        return status.to_string();
    }
    match status {
        "waiting for audio" => "ses bekleniyor".to_string(),
        "no recording found" => "kayıt bulunamadı".to_string(),
        s => match s.strip_prefix("live transcription · ") {
            Some(engine) => engine.to_string(),
            None => s.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friday_is_always_ahead() {
        let mon = NaiveDate::from_ymd_opt(2026, 11, 23).unwrap();
        assert_eq!(next_friday(mon), NaiveDate::from_ymd_opt(2026, 11, 27).unwrap());
        let fri = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        assert_eq!(next_friday(fri), NaiveDate::from_ymd_opt(2026, 12, 4).unwrap());
        let sat = NaiveDate::from_ymd_opt(2026, 11, 28).unwrap();
        assert_eq!(next_friday(sat), NaiveDate::from_ymd_opt(2026, 12, 4).unwrap());
    }

    #[test]
    fn next_call_dates_are_read_as_people_type_them() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 26).unwrap();
        let d = |y, m, d| NaiveDate::from_ymd_opt(y, m, d);
        assert_eq!(parse_next_call("5.12.2026", today), d(2026, 12, 5));
        assert_eq!(parse_next_call("5/12/2026", today), d(2026, 12, 5));
        assert_eq!(parse_next_call("2026-12-05", today), d(2026, 12, 5));
        assert_eq!(parse_next_call(" 05.12.26 ", today), d(2026, 12, 5));
        assert_eq!(parse_next_call("5.12.", today), d(2026, 12, 5));
        // A day and month without a year is the next such day.
        assert_eq!(parse_next_call("5.12", today), d(2026, 12, 5));
        assert_eq!(parse_next_call("3.1", today), d(2027, 1, 3));
        assert_eq!(parse_next_call("yarın", today), d(2026, 11, 27));
        assert_eq!(parse_next_call("Tomorrow", today), d(2026, 11, 27));
        assert_eq!(parse_next_call("+3", today), d(2026, 11, 29));
        for bad in ["", "31.2.2026", "next week", "+x", "1.2.3.4"] {
            assert_eq!(parse_next_call(bad, today), None, "{bad}");
        }
    }

    #[test]
    fn the_date_hint_uses_today_never_a_fixed_year() {
        let today = NaiveDate::from_ymd_opt(2031, 3, 4).unwrap();
        let text = date_forms(UiLanguage::Tr, today);
        assert!(text.contains("4.3.2031") && text.contains("4/3/2031") && text.contains("2031-03-04"), "{text}");
        assert!(!text.contains("2026"));
    }

    #[test]
    fn core_failures_become_plain_sentences() {
        use crate::core::SaveFailure;
        // ui-docs.2: the messages exactly as the core writes them, in both languages.
        for lang in [UiLanguage::Tr, UiLanguage::En] {
            let busy = format!("{} (calls.csv)", SaveFailure::FileBusy.message(lang));
            assert_eq!(failure_key(&busy), Some("card.save_locked"), "{busy}");
            for (why, key) in [
                (SaveFailure::FolderNotWritable, "card.save_folder"),
                (SaveFailure::CannotEncode, "card.save_char"),
                (SaveFailure::CallsHeaderBroken, "card.save_calls_header"),
                (SaveFailure::FileLocked, "card.save_failed"),
                (SaveFailure::Other, "card.save_failed"),
            ] {
                assert_eq!(failure_key(&why.message(lang)), Some(key), "{}", why.message(lang));
            }
        }
        assert_eq!(failure_key("Numara gizli"), Some("card.save_hidden"));
        assert_eq!(failure_key("Not kaydedildi"), None);
        assert_eq!(failure_key("Kişilere eklendi"), None);
    }

    /// A contact's card during an answered incoming call, for the note form tests.
    fn talking_card() -> Card {
        let now = Local::now();
        Card {
            id: 3,
            number: "+905550000001".into(),
            display_number: "0555 000 00 01".into(),
            number_unknown: false,
            direction: Direction::Incoming,
            direction_unknown: false,
            started: now,
            phase: CallPhase::Active,
            answered_at: Some(now),
            ended_at: None,
            duration_sec: None,
            reached: Some(true),
            contact: Some(ContactView { name: "Ayşe Örnek".into(), ..Default::default() }),
            phone_book_name: None,
            recent_calls: Vec::new(),
            compact: false,
            dirty: false,
            note_saved: false,
            saved_note: None,
            live: crate::core::LiveView::default(),
            transcript_status: String::new(),
            transcript_path: None,
            archive: None,
            recording: None,
            summary: None,
            message: None,
            demo: false,
        }
    }

    /// The note of the row the core wrote, as the card shows it.
    fn written(note: &str) -> Option<StagedNote> {
        Some(StagedNote { note: note.into(), ..Default::default() })
    }

    /// The last value the card sent with `SetDirty`.
    fn last_dirty(out: &[Command]) -> Option<bool> {
        out.iter().rev().find_map(|c| match c {
            Command::SetDirty { dirty, .. } => Some(*dirty),
            _ => None,
        })
    }

    #[test]
    fn text_typed_after_save_is_kept_when_the_earlier_note_is_written() {
        let mut card = talking_card();
        let mut form = CardForm::default();
        let mut out = Vec::new();
        let now = Instant::now();
        form.note = "ilgileniyor".into();
        sync_dirty(&card, &mut form, &mut out);
        assert_eq!(last_dirty(&out), Some(true));
        out.push(form.send_note(card.id, Local::now().date_naive()));
        // The core keeps the note for the end of the call and treats the card as clean.
        card.dirty = false;
        card.message = Some("Not alındı; görüşme bitince süresiyle birlikte kaydedilecek".into());
        form.acknowledge(&card, now);
        sync_dirty(&card, &mut form, &mut out);
        assert_eq!(form.note, "ilgileniyor", "the text stays until it is written");
        assert_eq!(last_dirty(&out), Some(false));

        // The user types on and picks an outcome: the card holds unsaved input again, and says so.
        form.note.push_str(", 3+1 istiyor");
        form.outcome = "Görüştük".into();
        sync_dirty(&card, &mut form, &mut out);
        assert_eq!(last_dirty(&out), Some(true), "the core must not close or hide this card");

        // After the call the core writes the note it was given; what was typed since stays.
        card.phase = CallPhase::Ended;
        card.note_saved = true;
        card.saved_note = written("ilgileniyor");
        card.message = Some("Not kaydedildi".into());
        form.acknowledge(&card, now);
        sync_dirty(&card, &mut form, &mut out);
        assert_eq!((form.outcome.as_str(), form.note.as_str()), ("Görüştük", "ilgileniyor, 3+1 istiyor"));
        assert!(form.unsaved());
        assert_eq!(last_dirty(&out), Some(true));
    }

    #[test]
    fn a_second_save_is_kept_until_the_core_writes_it() {
        let mut card = talking_card();
        card.phase = CallPhase::Ended;
        card.note_saved = true;
        card.saved_note = written("ilk not");
        card.message = Some("Not kaydedildi".into());
        let mut form = CardForm::default();
        let now = Instant::now();
        form.note = "ikinci not".into();
        let cmd = form.send_note(card.id, Local::now().date_naive());
        assert!(matches!(&cmd, Command::SaveNote { note, .. } if note == "ikinci not"), "{cmd:?}");

        // The row still holds the first note: the earlier write does not clear the new text.
        form.acknowledge(&card, now);
        card.message = Some("Not alındı; görüşme bitince süresiyle birlikte kaydedilecek".into());
        form.acknowledge(&card, now);
        assert_eq!(form.note, "ikinci not");

        // The write fails: the text stays, as the red sentence says, and counts as unsaved.
        card.message = Some("Kaydedilemedi: Dosya başka bir programda açık (Excel?); kapatıp yeniden deneyin".into());
        form.acknowledge(&card, now);
        assert_eq!(form.note, "ikinci not");
        assert!(form.unsaved());

        // A later try writes it, and only then the form clears.
        card.saved_note = written("ikinci not");
        card.message = Some("Not kaydedildi".into());
        form.acknowledge(&card, now);
        assert!(form.note.is_empty() && form.sent.is_none() && !form.unsaved());
    }

    const STAGED: &str = "Not alındı; görüşme bitince süresiyle birlikte kaydedilecek";
    const LOCKED: &str = "Kaydedilemedi: Dosya başka bir programda açık (Excel?); kapatıp yeniden deneyin";

    #[test]
    fn a_saved_note_survives_its_card_being_hidden_until_the_write_fails() {
        let mut card = talking_card();
        let mut cards = CardsUi::default();
        let mut state = AppState::new(crate::config::Config::default());
        state.cards = vec![card.clone()];
        state.call_in_progress = true;
        let (start, today) = (Instant::now(), Local::now().date_naive());
        let min = |n: u64| start + StdDuration::from_secs(n * 60);
        cards.prune(&state, start);
        let form = cards.forms.entry(card.id).or_default();
        form.note = "ilgileniyor".into();
        let _ = form.send_note(card.id, today);
        card.message = Some(STAGED.into());
        form.acknowledge(&card, start);
        assert!(!form.unsaved(), "Close no longer asks, the core holds the note");

        // Close during the call: the core hides the card until the call ends and the row is written.
        state.cards.clear();
        cards.prune(&state, min(1));
        state.call_in_progress = false;
        cards.prune(&state, min(20));

        // The write fails (calls.csv is open in Excel): the card comes back, the text still in its form.
        card.phase = CallPhase::Ended;
        card.message = Some(LOCKED.into());
        state.cards = vec![card.clone()];
        cards.prune(&state, min(21));
        let form = cards.forms.get_mut(&card.id).expect("the form of a hidden card with a pending save is kept");
        form.acknowledge(&card, min(21));
        assert_eq!(form.note, "ilgileniyor");
        assert!(form.unsaved(), "the note is not written yet");
        assert!(!form.save_would_erase(&card, today), "saving again sends the text");

        // Discarding what was typed since keeps the note given with Save, which the core still holds.
        form.note.push_str(", 3+1 istiyor");
        form.confirm_close = true;
        form.discard_unsaved();
        assert_eq!((form.note.as_str(), form.confirm_close), ("ilgileniyor", false));
    }

    #[test]
    fn forms_of_cards_that_are_gone_for_good_are_dropped() {
        let card = talking_card();
        let mut cards = CardsUi::default();
        let mut state = AppState::new(crate::config::Config::default());
        state.cards = vec![card.clone()];
        let start = Instant::now();
        cards.prune(&state, start);
        cards.forms.entry(card.id).or_default().note = "yazılmadı".into();
        state.cards.clear();
        cards.prune(&state, start);
        assert!(cards.forms.is_empty(), "nothing was saved: a closed card's typed text goes with it");

        state.cards = vec![card.clone()];
        let _ = cards.forms.entry(card.id).or_default().send_note(card.id, Local::now().date_naive());
        cards.prune(&state, start);
        state.cards.clear();
        cards.prune(&state, start + GONE_FORM_KEPT - StdDuration::from_secs(1));
        assert_eq!(cards.forms.len(), 1);
        // The core gave up on the hidden card long ago: its form goes too.
        cards.prune(&state, start + GONE_FORM_KEPT);
        assert!(cards.forms.is_empty());
    }

    #[test]
    fn a_hidden_form_is_kept_from_the_end_of_a_long_quiet_call() {
        let card = talking_card();
        let mut cards = CardsUi::default();
        let mut state = AppState::new(crate::config::Config::default());
        state.cards = vec![card.clone()];
        state.call_in_progress = true;
        let start = Instant::now();
        let min = |n: u64| start + StdDuration::from_secs(n * 60);
        cards.prune(&state, start);
        let _ = cards.forms.entry(card.id).or_default().send_note(card.id, Local::now().date_naive());

        // Saved and closed a minute in; with every card hidden and no transcript nothing repaints during the call.
        state.cards.clear();
        cards.prune(&state, min(1));
        // The frame of the call's end comes 40 minutes later: the core keeps the card 30 more minutes from here.
        state.call_in_progress = false;
        cards.prune(&state, min(41));
        assert_eq!(cards.forms.len(), 1, "the clock starts when the call is seen to end");
        cards.prune(&state, min(41) + GONE_FORM_KEPT - StdDuration::from_secs(1));
        assert_eq!(cards.forms.len(), 1);
        cards.prune(&state, min(41) + GONE_FORM_KEPT);
        assert!(cards.forms.is_empty());
    }

    #[test]
    fn an_empty_save_never_replaces_a_note() {
        let mut card = talking_card();
        let mut form = CardForm::default();
        let today = Local::now().date_naive();
        assert!(!form.save_would_erase(&card, today), "nothing is held: an empty Save loses nothing");
        form.note = "ilgileniyor".into();
        let _ = form.send_note(card.id, today);
        form.note = " \n".into();
        assert!(form.save_would_erase(&card, today), "the core holds the sent note");

        // Written and cleared from the form: an empty Save would still empty the row.
        card.saved_note = written("ilgileniyor");
        card.message = Some("Not kaydedildi".into());
        form.note.clear();
        form.acknowledge(&card, Instant::now());
        assert!(form.sent.is_none());
        assert!(form.save_would_erase(&card, today));
        form.outcome = "Görüştük".into();
        assert!(!form.save_would_erase(&card, today), "another text replaces the note");
    }

    #[test]
    fn whitespace_or_another_spelling_of_the_date_after_save_is_not_unsaved_input() {
        let mut card = talking_card();
        let mut form = CardForm::default();
        let mut out = Vec::new();
        let now = Instant::now();
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        form.note = "ilgileniyor".into();
        form.next_call = "yarın".into();
        let cmd = form.send_note(card.id, today);
        assert!(matches!(&cmd, Command::SaveNote { next_call, .. } if next_call == "2026-12-04"), "{cmd:?}");
        card.message = Some(STAGED.into());
        form.acknowledge(&card, now);
        sync_dirty(&card, &mut form, &mut out);

        // Enter in the note box, a space after the date, the same day written out: the core would write the same.
        form.note.push('\n');
        form.next_call = "4.12.2026 ".into();
        sync_dirty(&card, &mut form, &mut out);
        assert!(!form.unsaved());
        assert_eq!(last_dirty(&out), None, "the card never became dirty");

        // The core writes the note: the form clears, so the card is not left dirty with a note already written.
        card.phase = CallPhase::Ended;
        card.saved_note =
            Some(StagedNote { note: "ilgileniyor".into(), next_call: "2026-12-04".into(), ..Default::default() });
        card.message = Some("Not kaydedildi".into());
        form.acknowledge(&card, now);
        assert!(form.note.is_empty() && form.next_call.is_empty() && form.sent.is_none());

        // Another day, or a date that does not read, is input the core does not hold.
        let _ = form.send_note(card.id, today);
        form.next_call = "+2".into();
        assert!(form.unsaved());
        form.next_call = "salı".into();
        assert!(form.unsaved());
    }

    #[test]
    fn an_outgoing_call_is_not_called_answered_before_the_call_log_says_so() {
        let mut card = talking_card();
        card.direction = Direction::Outgoing;
        card.answered_at = None;
        card.reached = None;
        let line = status_parts(&card, UiLanguage::Tr, card.started + Duration::seconds(12)).join(" ");
        assert!(line.contains("Arama sürüyor") && line.contains("00:12"), "{line}");
        assert!(!line.contains("Görüşme sürüyor"), "{line}");
        for l in [UiLanguage::Tr, UiLanguage::En] {
            let hint = t(l, outcome_hint(card.reached));
            assert!(!hint.contains("Ulaşıldı olarak") && !hint.contains("Recorded as reached"), "{hint}");
        }
        // An answered call is a talk, timed from the answer.
        let card = talking_card();
        let line = status_parts(&card, UiLanguage::Tr, card.started + Duration::seconds(5)).join(" ");
        assert!(line.contains("Görüşme sürüyor") && line.contains("00:05"), "{line}");
        assert_eq!(outcome_hint(Some(true)), "card.outcome_hint_reached");
    }

    #[test]
    fn a_pick_that_left_the_list_stays_visible() {
        let reached = vec!["Görüştük".to_string(), "Sonra ara".to_string()];
        assert_eq!(shown_chips(&reached, "Sonra ara"), reached);
        let not_reached = vec!["Açmadı".to_string()];
        assert_eq!(shown_chips(&not_reached, "Görüştük"), ["Açmadı", "Görüştük"]);
        assert_eq!(shown_chips(&not_reached, ""), ["Açmadı"]);
    }

    #[test]
    fn truncation_keeps_whole_chars() {
        assert_eq!(truncate("\u{11f}\u{131}\u{fc}\u{15f}\u{e7}\u{f6} abc", 3), "\u{11f}\u{131}\u{fc}\u{2026}");
        assert_eq!(truncate("a  b", 10), "a b");
    }

    /// A card opened in the middle of a call whose number could not be read, driven with clicks.
    #[test]
    fn card_without_a_number_says_so_and_lets_the_user_pick_the_contact() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;

        use crate::core::LiveView;
        use crate::leads::{ContactSummary, ListRow, fold};

        struct World {
            card: Card,
            form: CardForm,
            list: ListSnapshot,
            profile: Profile,
            out: Vec<Command>,
            player: Player,
            fonts: bool,
        }
        let row = |name: &str, phone: &str| ListRow {
            summary: ContactSummary {
                id: String::new(),
                name: name.into(),
                phone: phone.into(),
                status: String::new(),
                next_step: String::new(),
                next_step_date: String::new(),
            },
            search: fold(&format!("{name} {phone}")),
            key: format!("tel:{phone}"),
            due: String::new(),
            due_unreadable: false,
            shown: Vec::new(),
            followup: Default::default(),
            has_number: true,
            whatsapp_id: String::new(),
        };
        let card = Card {
            id: 7,
            number: String::new(),
            display_number: String::new(),
            number_unknown: true,
            direction: Direction::Outgoing,
            direction_unknown: true,
            started: Local::now(),
            phase: CallPhase::Active,
            answered_at: None,
            ended_at: None,
            duration_sec: None,
            reached: None,
            contact: None,
            phone_book_name: None,
            recent_calls: Vec::new(),
            compact: false,
            dirty: false,
            note_saved: false,
            saved_note: None,
            live: LiveView::default(),
            transcript_status: String::new(),
            transcript_path: None,
            archive: None,
            recording: None,
            summary: None,
            message: None,
            demo: false,
        };
        let list = ListSnapshot {
            revision: 1,
            rows: vec![row("Selin Kaya", "+905321112233"), row("Deniz Aydın", "+905321112244")],
            ..Default::default()
        };
        let world = World {
            card,
            form: CardForm::default(),
            list,
            profile: Profile::default(),
            out: Vec::new(),
            player: Player::default(),
            fonts: false,
        };
        let mut h = Harness::builder().with_size(egui::vec2(CARD_WIDTH, 900.0)).build_state(
            |ctx, w: &mut World| {
                // The app's fonts (with the "bold" family) take effect from the next frame, as in the app.
                if !w.fonts {
                    crate::ui::theme::install_fonts(ctx);
                    crate::ui::theme::apply(ctx);
                    w.fonts = true;
                    ctx.request_repaint();
                    return;
                }
                let World { card, form, list, profile, out, player, .. } = w;
                let env = CardEnv { lang: UiLanguage::Tr, profile, monitor: None };
                let mut draw = Draw { list, env: &env, player, foldable: false };
                egui::CentralPanel::default().show(ctx, |ui| card_ui(ui, card, form, &mut draw, out));
            },
            world,
        );
        h.run_steps(2);

        // The card says the number could not be read (not "hidden"), and does not guess the direction.
        h.get_by_label("Numara alınamadı");
        assert!(h.query_by_label("Gizli numara").is_none());
        h.get_by_label_contains("Görüşme");
        assert!(h.query_by_label_contains("Giden arama").is_none());
        // Adding or marking a card without a number cannot work, so those are not offered.
        assert!(h.query_by_label("Kişisel numara").is_none());
        assert!(h.query_by_label("Kişilere ekle").is_none());

        // Searching the list by name and clicking the contact picks its number.
        h.get_by_role(egui::accesskit::Role::TextInput).focus();
        h.run_steps(1);
        h.get_by_role(egui::accesskit::Role::TextInput).type_text("selin");
        h.run_steps(2);
        assert!(h.query_by_label_contains("Deniz Aydın").is_none());
        h.get_by_label_contains("Selin Kaya").click();
        h.run_steps(2);
        assert!(
            matches!(h.state().out.as_slice(), [.., Command::PickNumber { card: 7, number }] if number == "+905321112233"),
            "{:?}",
            h.state().out
        );

        // A number that is not in the list can be typed and used as it is.
        h.get_by_role(egui::accesskit::Role::TextInput).focus();
        h.run_steps(1);
        h.get_by_role(egui::accesskit::Role::TextInput).type_text("0532 999 88 77");
        h.run_steps(2);
        h.get_by_label_contains("Listede bulunamadı");
        h.get_by_label("Bu numarayı kullan: 0532 999 88 77").click();
        h.run_steps(2);
        assert!(
            matches!(h.state().out.as_slice(), [.., Command::PickNumber { card: 7, number }] if number == "0532 999 88 77"),
            "{:?}",
            h.state().out
        );
    }

    // ---- the card window: several cards, the player

    /// A contact's card whose call ended a while ago, without a note.
    fn ended_card(id: CardId, name: &str) -> Card {
        let mut card = talking_card();
        card.id = id;
        card.number = format!("+90555000000{id}");
        card.display_number = format!("0555 000 00 0{id}");
        card.contact = Some(ContactView { name: name.into(), ..Default::default() });
        card.started -= Duration::minutes(5);
        card.phase = CallPhase::Ended;
        card.ended_at = Some(Local::now() - Duration::minutes(3));
        card.duration_sec = Some(95);
        card
    }

    /// The card window as the app draws it, in Turkish, over `state`.
    struct Window {
        cards: CardsUi,
        state: AppState,
        profile: Profile,
        out: Vec<Command>,
        fonts: bool,
    }

    fn window(cards: CardsUi, list: Vec<Card>) -> egui_kittest::Harness<'static, Window> {
        let mut state = AppState::new(crate::config::Config::default());
        state.cards = list;
        let world = Window { cards, state, profile: Profile::default(), out: Vec::new(), fonts: false };
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(CARD_WIDTH, 1400.0)).build_state(
            |ctx, w: &mut Window| {
                // The app's fonts (with the "bold" family) take effect from the next frame, as in the app.
                if !w.fonts {
                    crate::ui::theme::install_fonts(ctx);
                    crate::ui::theme::apply(ctx);
                    w.fonts = true;
                    ctx.request_repaint();
                    return;
                }
                let Window { cards, state, profile, out, .. } = w;
                let env = CardEnv { lang: UiLanguage::Tr, profile, monitor: None };
                cards.prune(state, Instant::now());
                egui::CentralPanel::default().show(ctx, |ui| {
                    cards.cards_ui(ui, state, &env, out, 1400.0);
                });
            },
            world,
        );
        h.run_steps(2);
        h
    }

    #[test]
    fn older_finished_cards_fold_to_one_line_and_open_again() {
        use egui_kittest::kittest::Queryable;

        // Oldest first, as the core lists them: a finished conversation without a note, then the call going on now.
        let mut h = window(CardsUi::default(), vec![ended_card(1, "Ali Örnek"), talking_card()]);
        let saves = |h: &egui_kittest::Harness<'_, Window>| h.query_all_by_label("Kaydet").count();
        // The newest card is full; the older one folds: who, when, what is left to do, and "Aç". No note form.
        h.get_by_label("Ayşe Örnek");
        h.get_by_label("Ali Örnek");
        h.get_by_label_contains("1 dk 35 sn");
        h.get_by_label("Bilgiler girilmedi");
        assert_eq!(saves(&h), 1, "only the newest card's note form");
        assert!(h.query_by_label("Küçült").is_none(), "the newest card does not fold");

        h.get_by_label("Aç").click();
        h.run_steps(2);
        assert_eq!(saves(&h), 2, "opened: its note form is there");
        assert!(h.query_by_label("Aç").is_none());
        h.get_by_label("Küçült").click();
        h.run_steps(2);
        assert_eq!(saves(&h), 1, "folded again");
        h.get_by_label("Aç");

        // The newest card goes: the older one is the newest now and is drawn full, whatever it was before.
        h.state_mut().state.cards.truncate(1);
        h.run_steps(2);
        assert_eq!(saves(&h), 1);
        assert!(h.query_by_label("Aç").is_none() && h.query_by_label("Küçült").is_none());
    }

    /// The form of a Save the core was given for `note`, as the card holds it after Save.
    fn sent_form(note: &str, failed: bool) -> CardForm {
        let asked = StagedNote { note: note.into(), ..Default::default() };
        let sent = SentNote { asked, day: Local::now().date_naive(), failed };
        CardForm { note: note.into(), sent: Some(sent), ..Default::default() }
    }

    #[test]
    fn a_folded_card_says_what_is_left_to_do() {
        use egui_kittest::kittest::Queryable;

        // A failed save: the same plain sentence as on the full card, in red. The note it did not write is unsaved
        // input too, but the failure says more.
        let mut failed = ended_card(1, "Ali Örnek");
        failed.message = Some(LOCKED.into());
        // A saved note.
        let mut saved = ended_card(2, "Can Örnek");
        saved.note_saved = true;
        saved.saved_note = written("teklif istedi");
        saved.message = Some("Not kaydedildi".into());
        let mut cards = CardsUi::default();
        cards.forms.insert(1, sent_form("geri arayacak", true));
        let h = window(cards, vec![failed, saved, talking_card()]);
        h.get_by_label(t(UiLanguage::Tr, "card.save_locked"));
        assert!(h.state().cards.forms[&1].unsaved());
        assert!(h.query_by_label("Kaydedilmemiş not var").is_none());
        h.get_by_label("Not kaydedildi");
        assert_eq!(h.query_all_by_label("Aç").count(), 2);
    }

    /// A folded card still runs the per-frame work, drawn as the app draws it: its unsaved input keeps it dirty (and
    /// the line says so), and the core's write of the note it sent clears its form.
    #[test]
    fn a_folded_card_keeps_its_bookkeeping() {
        use egui_kittest::kittest::Queryable;

        let typed = ended_card(1, "Ali Örnek");
        let mut wrote = ended_card(2, "Can Örnek");
        wrote.note_saved = true;
        wrote.saved_note = written("teklif istedi");
        let mut cards = CardsUi::default();
        cards.forms.insert(1, CardForm { note: "geri arayacak".into(), ..Default::default() });
        cards.forms.insert(2, sent_form("teklif istedi", false));
        let h = window(cards, vec![typed, wrote, talking_card()]);
        assert_eq!(h.query_all_by_label("Aç").count(), 2, "both are folded");
        h.get_by_label("Kaydedilmemiş not var");
        let out = &h.state().out;
        assert!(out.iter().any(|c| matches!(c, Command::SetDirty { card: 1, dirty: true })), "{out:?}");
        let form = &h.state().cards.forms[&2];
        assert!(form.sent.is_none() && form.note.is_empty(), "the write was taken in");
    }

    /// An unknown number's finished card, kept for its note, whose "Personal" was confirmed just before the next call
    /// rang: it stays full with its countdown and Undo until the mark is sent (a folded one would hide them), and
    /// folds only then.
    #[test]
    fn a_pending_personal_keeps_an_older_card_open() {
        use egui_kittest::kittest::Queryable;

        let mut unknown = ended_card(1, "");
        unknown.contact = None;
        let mut cards = CardsUi::default();
        cards.forms.insert(1, CardForm { personal_at: Some(Instant::now() + PERSONAL_UNDO), ..Default::default() });
        let mut h = window(cards, vec![unknown, talking_card()]);
        h.get_by_label("Geri al");
        h.get_by_label_contains("Kişisel olarak işaretleniyor");
        assert!(h.query_by_label("Aç").is_none() && h.query_by_label("Küçült").is_none());
        let marked = |h: &egui_kittest::Harness<'_, Window>| {
            h.state().out.iter().any(|c| matches!(c, Command::MarkPersonal { card: 1 }))
        };
        assert!(!marked(&h));

        // The undo time is over: the mark goes, and only then does the card fold.
        h.state_mut().cards.forms.get_mut(&1).unwrap().personal_at = Some(Instant::now());
        h.run_steps(2);
        assert!(marked(&h), "{:?}", h.state().out);
        h.get_by_label("Aç");
        assert!(h.query_by_label("Geri al").is_none());
        // Should a card with a pending Personal ever be folded, its line says so.
        let pending = CardForm { personal_at: Some(Instant::now()), ..Default::default() };
        let card = ended_card(1, "Ali Örnek");
        assert_eq!(folded_state(&card, &pending, UiLanguage::Tr), (t(UiLanguage::Tr, "card.personal_pending"), ACCENT));
    }

    /// What the fake device says its mode is.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    enum FakeMode {
        #[default]
        Stopped,
        Playing,
        Paused,
        /// Neither: a passing state ("not ready", "seeking") or a status call that failed.
        Unclear,
    }

    /// What the fake track was asked, shared with the test.
    #[derive(Default)]
    struct FakeLog {
        opened: usize,
        plays: Vec<u64>,
        pauses: usize,
        position: u64,
        mode: FakeMode,
        dropped: bool,
    }

    type Shared = std::rc::Rc<std::cell::RefCell<FakeLog>>;

    struct FakeTrack(Shared);

    impl crate::ui::player::Track for FakeTrack {
        fn play_from(&mut self, ms: u64) -> bool {
            let mut log = self.0.borrow_mut();
            log.plays.push(ms);
            log.position = ms;
            log.mode = FakeMode::Playing;
            true
        }

        fn pause(&mut self) {
            let mut log = self.0.borrow_mut();
            log.pauses += 1;
            log.mode = FakeMode::Paused;
        }

        fn position_ms(&mut self) -> Option<u64> {
            Some(self.0.borrow().position)
        }

        fn stopped(&mut self) -> bool {
            self.0.borrow().mode == FakeMode::Stopped
        }
    }

    impl Drop for FakeTrack {
        fn drop(&mut self) {
            self.0.borrow_mut().dropped = true;
        }
    }

    fn fake_player() -> (CardsUi, Shared) {
        let log = Shared::default();
        let shared = log.clone();
        let open: crate::ui::player::Opener = Box::new(move |_| {
            shared.borrow_mut().opened += 1;
            Some(Box::new(FakeTrack(shared.clone())))
        });
        (CardsUi::with_opener(open), log)
    }

    /// A silent recording as the phone's recorder writes it (16-bit, 16 kHz, stereo).
    fn silent_wav(path: &std::path::Path, secs: u32) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..16_000 * secs * 2 {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn a_finished_card_plays_its_recording() {
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("call.wav");
        silent_wav(&wav, 3);
        let mut card = ended_card(1, "Ayşe Örnek");
        card.archive = Some(dir.path().to_path_buf());
        card.recording = Some(wav);
        let (cards, log) = fake_player();
        let mut h = window(cards, vec![card]);
        // The length comes from the file before anything is opened.
        h.get_by_label("0:00 / 0:03");
        h.get_by_label("Klasörü aç");
        assert_eq!(log.borrow().opened, 0);

        h.get_by_label("\u{25b6}").click();
        h.run_steps(2);
        assert_eq!((log.borrow().opened, log.borrow().plays.clone()), (1, vec![0]));
        // Playing: the time follows the track, and the button pauses.
        log.borrow_mut().position = 1_500;
        h.run_steps(2);
        h.get_by_label("0:01 / 0:03");
        h.get_by_label("\u{23f8}").click();
        h.run_steps(2);
        assert_eq!(log.borrow().pauses, 1);
        // Play again goes on from where it was paused, on the same track.
        h.get_by_label("\u{25b6}").click();
        h.run_steps(2);
        assert_eq!((log.borrow().opened, log.borrow().plays.clone()), (1, vec![0, 1_500]));

        // The card is closed while it plays: the track goes (the sound stops).
        assert!(!log.borrow().dropped);
        h.state_mut().state.cards.clear();
        h.run_steps(1);
        assert!(log.borrow().dropped);
    }

    #[test]
    fn a_recording_pauses_when_a_new_call_folds_its_card() {
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("call.wav");
        silent_wav(&wav, 3);
        let mut card = ended_card(1, "Ali Örnek");
        card.recording = Some(wav);
        let (cards, log) = fake_player();
        let mut h = window(cards, vec![card]);
        h.get_by_label("\u{25b6}").click();
        h.run_steps(2);
        log.borrow_mut().position = 2_000;
        // The next call rings: the playing card folds, and its recording stops where it was.
        h.state_mut().state.cards.push(talking_card());
        h.run_steps(2);
        assert_eq!((log.borrow().pauses, log.borrow().mode), (1, FakeMode::Paused));
        assert!(!log.borrow().dropped, "the card is still there");
        // Opened again, it goes on from there.
        h.get_by_label("Aç").click();
        h.run_steps(2);
        h.get_by_label("0:02 / 0:03");
        h.get_by_label("\u{25b6}").click();
        h.run_steps(2);
        assert_eq!(log.borrow().plays, vec![0, 2_000]);
    }

    #[test]
    fn the_recording_plays_to_its_end_and_starts_over() {
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("call.wav");
        silent_wav(&wav, 3);
        let mut card = ended_card(1, "Ayşe Örnek");
        card.recording = Some(wav);
        let (cards, log) = fake_player();
        let mut h = window(cards, vec![card]);
        h.get_by_label("\u{25b6}").click();
        h.run_steps(2);
        // The device stops at the end: the row is back to "play" at 0:00, and the next play starts from the start.
        {
            let mut l = log.borrow_mut();
            l.position = 3_000;
            l.mode = FakeMode::Stopped;
        }
        h.run_steps(2);
        h.get_by_label("0:00 / 0:03");
        assert_eq!(log.borrow().pauses, 0, "a stopped device is not paused");
        h.get_by_label("\u{25b6}").click();
        h.run_steps(2);
        assert_eq!(log.borrow().plays, vec![0, 0]);
    }

    /// Only a stopped device or the end of the recording ends playback: a passing state or a status call that failed
    /// keeps the row playing where it was (the pause button still works). When the length is reached before the
    /// device stops, the device is paused, so it does not play on behind "play".
    #[test]
    fn only_a_stopped_device_or_the_end_ends_playback() {
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("call.wav");
        silent_wav(&wav, 3);
        let mut card = ended_card(1, "Ayşe Örnek");
        card.recording = Some(wav);
        let (cards, log) = fake_player();
        let mut h = window(cards, vec![card]);
        h.get_by_label("\u{25b6}").click();
        h.run_steps(2);
        {
            let mut l = log.borrow_mut();
            l.position = 1_500;
            l.mode = FakeMode::Unclear;
        }
        h.run_steps(2);
        h.get_by_label("0:01 / 0:03");
        h.get_by_label("\u{23f8}");
        assert_eq!(log.borrow().pauses, 0);

        // The device still says it plays at the length: the row ends at 0:00 and the device is paused.
        {
            let mut l = log.borrow_mut();
            l.position = 3_000;
            l.mode = FakeMode::Playing;
        }
        h.run_steps(2);
        h.get_by_label("0:00 / 0:03");
        h.get_by_label("\u{25b6}");
        assert_eq!((log.borrow().pauses, log.borrow().mode), (1, FakeMode::Paused));
    }

    /// A card marked personal closes its recording in the frame the mark goes out, before the runtime deletes the
    /// file (Windows does not delete a file an open device holds), and offers it no more. Both ways the mark goes: the
    /// undo time runs out, or "Kapat" is pressed during it.
    #[test]
    fn a_card_marked_personal_closes_its_recording() {
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("call.wav");
        silent_wav(&wav, 3);
        for close in [false, true] {
            let mut card = ended_card(1, "");
            card.contact = None;
            card.recording = Some(wav.clone());
            let (cards, log) = fake_player();
            let mut h = window(cards, vec![card]);
            h.get_by_label("\u{25b6}").click();
            h.run_steps(2);
            h.get_by_label("\u{23f8}").click();
            h.run_steps(2);
            let undo_ends = if close { Instant::now() + PERSONAL_UNDO } else { Instant::now() };
            h.state_mut().cards.forms.get_mut(&1).unwrap().personal_at = Some(undo_ends);
            h.run_steps(1);
            if close {
                assert!(!log.borrow().dropped, "nothing is sent during the undo time");
                h.get_by_label("Kapat").click();
                h.run_steps(1);
            }
            let out = &h.state().out;
            assert!(out.iter().any(|c| matches!(c, Command::MarkPersonal { card: 1 })), "{out:?}");
            assert!(log.borrow().dropped, "closed in the frame the mark went out (close: {close})");
            h.run_steps(1);
            assert!(h.query_by_label("\u{25b6}").is_none() && h.query_by_label("\u{23f8}").is_none());
            assert_eq!(log.borrow().opened, 1);
        }
    }

    #[test]
    fn a_recording_that_cannot_be_played_says_so_and_offers_the_system_player() {
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("call.wav");
        silent_wav(&wav, 3);
        let mut card = ended_card(1, "Ayşe Örnek");
        card.recording = Some(wav);
        let mut h = window(CardsUi::with_opener(Box::new(|_| None)), vec![card]);
        assert!(h.query_by_label("Kayıt çalınamadı.").is_none());
        h.get_by_label("\u{25b6}").click();
        h.run_steps(2);
        h.get_by_label("Kayıt çalınamadı.");
        h.get_by_label("Oynatıcıda aç");
    }

    #[test]
    fn no_player_without_a_recording_file() {
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("call.wav");
        silent_wav(&wav, 3);
        let none = ended_card(1, "Ali Örnek");
        let mut gone = ended_card(2, "Can Örnek");
        gone.recording = Some(dir.path().join("discarded.wav"));
        // A call still going on has no recording to play yet, even if one is named.
        let mut live = talking_card();
        live.recording = Some(wav);
        for card in [none, gone, live] {
            let (cards, log) = fake_player();
            let h = window(cards, vec![card]);
            assert!(h.query_by_label("\u{25b6}").is_none());
            assert!(h.query_by_label_contains(" / 0:0").is_none());
            assert_eq!(log.borrow().opened, 0);
        }
    }
}
