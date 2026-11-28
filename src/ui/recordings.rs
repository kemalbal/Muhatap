//! The recordings tab: every archived call, newest first, with buttons to play its audio, read its transcript and
//! open its folder. Calls made while the phone was away from the PC show up here once the phone connects again and
//! their recordings are fetched.
//!
//! The core reads the archive ([`Command::LoadRecordings`]) when the tab is opened and again whenever a call is
//! archived, so the tab only filters and draws.

use eframe::egui::{self, Align, FontId, Layout, Margin, RichText, ScrollArea, TextEdit, Ui, Vec2};

use super::card::{duration_text, open_folder};
use super::i18n::t;
use super::theme::{self, LINE, RED};
use crate::config::UiLanguage;
use crate::core::{AppState, Command, RecordingRow};
use crate::leads::fold;
use crate::store::Direction;
use crate::store::archive::ArchiveState;

const ROW_H: f32 = 34.0;

#[derive(Default)]
pub struct RecordingsUi {
    query: String,
    /// The archive was asked for since the tab was last opened.
    requested: bool,
}

impl RecordingsUi {
    /// The tab was opened: read the archive again.
    pub fn reopen(&mut self) {
        self.requested = false;
    }

    pub fn ui(&mut self, ui: &mut Ui, st: &AppState, l: UiLanguage, out: &mut Vec<Command>) {
        if !self.requested {
            self.requested = true;
            out.push(Command::LoadRecordings);
        }
        let rows: Vec<&RecordingRow> = st
            .recordings
            .as_ref()
            .map(|v| v.rows.iter().filter(|r| matches(r, &self.query)).collect())
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label(theme::section(t(l, "rec.title")));
            if let Some(v) = &st.recordings {
                let n = if self.query.trim().is_empty() { v.rows.len() } else { rows.len() };
                ui.label(theme::muted(t(l, "rec.count").replace("{n}", &n.to_string())));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::button(ui, t(l, "rec.refresh")).clicked() {
                    out.push(Command::LoadRecordings);
                }
            });
        });
        ui.add_space(4.0);
        ui.add(
            TextEdit::singleline(&mut self.query)
                .hint_text(theme::muted(t(l, "rec.search_hint")))
                .font(FontId::proportional(15.0))
                .margin(Margin::symmetric(8, 6))
                .desired_width(f32::INFINITY),
        );
        ui.add_space(6.0);
        let Some(view) = &st.recordings else {
            ui.label(theme::muted(t(l, "rec.loading")));
            return;
        };
        if view.rows.is_empty() {
            ui.label(theme::muted(t(l, "rec.empty")));
            return;
        }
        if rows.is_empty() {
            ui.label(theme::muted(t(l, "rec.no_match")));
            return;
        }
        ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, ROW_H, rows.len(), |ui, range| {
            for r in &rows[range] {
                row_ui(ui, r, l);
            }
        });
    }
}

/// One line: date, direction, name and number, duration, state; buttons on the right.
fn row_ui(ui: &mut Ui, r: &RecordingRow, l: UiLanguage) {
    let w = ui.available_width();
    ui.allocate_ui_with_layout(Vec2::new(w, ROW_H), Layout::right_to_left(Align::Center), |ui| {
        ui.set_min_size(Vec2::new(w, ROW_H));
        if theme::button(ui, t(l, "rec.folder")).clicked() {
            open_folder(&r.folder);
        }
        if let Some(p) = &r.transcript
            && theme::button(ui, t(l, "rec.transcript")).clicked()
        {
            open_file(p);
        }
        if let Some(p) = &r.audio
            && theme::primary_button(ui, t(l, "rec.play")).clicked()
        {
            open_file(p);
        }
        ui.add_space(8.0);
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            // Nothing may run under the buttons, however narrow the window.
            ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
            ui.label(theme::muted(r.start.format("%d.%m.%Y %H:%M").to_string()));
            let dir = match r.direction {
                Direction::Incoming => t(l, "rec.in"),
                Direction::Outgoing => t(l, "rec.out"),
            };
            ui.label(theme::hint(dir));
            let who = if !r.name.is_empty() {
                r.name.as_str()
            } else if !r.number.is_empty() {
                r.number.as_str()
            } else {
                t(l, "rec.hidden")
            };
            // Number, duration and state keep their width; the name is cut to what is left.
            let mut tail: Vec<RichText> = Vec::new();
            if !r.name.is_empty() && !r.number.is_empty() {
                tail.push(theme::muted(&r.number));
            }
            if let Some(d) = r.duration_sec.filter(|d| *d > 0) {
                tail.push(theme::hint(duration_text(d, l)));
            }
            tail.extend(state_text(r, l));
            let gap = ui.spacing().item_spacing.x;
            let tail_w: f32 = tail.iter().map(|t| text_width(ui, t) + gap).sum();
            let name_w = (ui.available_width() - tail_w).max(MIN_NAME_W);
            ui.allocate_ui_with_layout(Vec2::new(name_w, ROW_H), Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(theme::bold(who)).truncate());
            });
            for t in tail {
                ui.add(egui::Label::new(t).truncate());
            }
        });
    });
    let y = ui.cursor().top();
    ui.painter().hline(ui.min_rect().x_range(), y, egui::Stroke::new(1.0_f32, LINE));
}

/// The name keeps at least this much room before the rest of the line is cut.
const MIN_NAME_W: f32 = 80.0;

/// The width `text` takes on one line.
fn text_width(ui: &Ui, text: &RichText) -> f32 {
    egui::WidgetText::from(text.clone())
        .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::FontSelection::Default)
        .size()
        .x
}

/// What is missing or going on, when it is not simply finished.
fn state_text(r: &RecordingRow, l: UiLanguage) -> Option<RichText> {
    match &r.state {
        Some(ArchiveState::Done) | None => None,
        Some(ArchiveState::Pending) => Some(theme::hint(t(l, "rec.pending"))),
        Some(ArchiveState::NoRecording) => Some(theme::hint(t(l, "rec.no_audio"))),
        Some(ArchiveState::Failed(why)) => {
            Some(RichText::new(format!("{}: {why}", t(l, "rec.failed"))).color(RED).size(13.0))
        }
    }
}

/// Name, number (digits only, so any spacing matches) or date (`27.11.2026` or `2026-11-27`).
fn matches(r: &RecordingRow, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    let digits: String = q.chars().filter(char::is_ascii_digit).collect();
    let row_digits: String = r.number.chars().filter(char::is_ascii_digit).collect();
    // A national number (0532…) matches its international form (90532…) and the other way round.
    let national = digits.trim_start_matches('0');
    let digits_only = q.chars().all(|c| c.is_ascii_digit() || c.is_whitespace() || c == '+');
    fold(&r.name).contains(&fold(q))
        || r.start.format("%d.%m.%Y %Y-%m-%d").to_string().contains(q)
        || (digits_only && national.len() >= 3 && row_digits.contains(national))
}

fn open_file(path: &std::path::Path) {
    let p = path.to_string_lossy().replace('/', "\\");
    if let Err(e) = crate::cli::open_url(&p) {
        log::warn!("opening {p}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use chrono::{Local, TimeZone};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;
    use crate::config::Config;
    use crate::core::{Connection, RecordingsView};

    fn rec(name: &str, number: &str, state: ArchiveState, audio: bool) -> RecordingRow {
        RecordingRow {
            folder: PathBuf::from("calls/2026-11/x"),
            start: Local.with_ymd_and_hms(2026, 11, 25, 14, 5, 0).unwrap(),
            name: name.into(),
            number: number.into(),
            direction: Direction::Incoming,
            duration_sec: Some(192),
            state: Some(state),
            audio: audio.then(|| PathBuf::from("calls/2026-11/x/call.wav")),
            transcript: None,
        }
    }

    #[test]
    fn search_matches_name_number_and_date() {
        let r = rec("Şule Işık", "+90 532 111 22 33", ArchiveState::Done, true);
        for q in ["", "şule", "SULE ışık", "0532 111", "5321112233", "25.11.2026", "2026-11-25"] {
            assert!(matches(&r, q), "{q:?} should match");
        }
        for q in ["ahmet", "0533", "26.11.2026", "12"] {
            assert!(!matches(&r, q), "{q:?} should not match");
        }
    }

    struct World {
        tab: RecordingsUi,
        st: AppState,
        out: Vec<Command>,
        fonts: bool,
    }

    #[test]
    fn opening_the_tab_loads_the_archive_and_lists_the_calls() {
        let st = AppState {
            connection: Connection::Off,
            loading: false,
            recordings: Some(Arc::new(RecordingsView {
                revision: 1,
                rows: vec![
                    rec("Selin Kaya", "0532 111 22 33", ArchiveState::Done, true),
                    rec("", "", ArchiveState::NoRecording, false),
                ],
            })),
            ..AppState::new(Config::default())
        };
        let mut h = Harness::builder().with_size(egui::vec2(820.0, 600.0)).build_state(
            |ctx, w: &mut World| {
                // The app's fonts (with the "bold" family) take effect from the next frame, as in the app.
                if !w.fonts {
                    crate::ui::theme::install_fonts(ctx);
                    crate::ui::theme::apply(ctx);
                    w.fonts = true;
                    ctx.request_repaint();
                    return;
                }
                let World { tab, st, out, .. } = w;
                egui::CentralPanel::default().show(ctx, |ui| tab.ui(ui, st, UiLanguage::Tr, out));
            },
            World { tab: RecordingsUi::default(), st, out: Vec::new(), fonts: false },
        );
        h.run();
        assert!(matches!(h.state().out.as_slice(), [Command::LoadRecordings]), "the first frame asks for the archive");
        h.get_by_label("Selin Kaya");
        h.get_by_label("Gizli numara");
        h.get_by_label("Ses kaydı yok");
        assert_eq!(h.query_all_by_label("Dinle").count(), 1, "only a call with audio can be played");
        h.get_by_label("2 kayıt");
    }
}
