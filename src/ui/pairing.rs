//! Phone pairing panel: steps that start from a stock phone (Developer options, Wireless debugging), a QR code to scan
//! from Android's "Pair device with QR code", plus a fallback form for the IP:port and six-digit code shown by "Pair
//! device with pairing code". Pairing runs on a worker thread.
//!
//! The QR code appears only after "Start pairing": the computer listens for the phone only from then on, and a code
//! scanned earlier would fail. Errors are shown as plain sentences; adb's own output goes to the log.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use eframe::egui::{Context, RichText, Sense, TextEdit, Ui, Vec2};

use super::Hooks;
use super::i18n::t;
use super::theme::{self, ACCENT, GREEN, RED};
use crate::config::{Config, UiLanguage};
use crate::core::Command;
use crate::paths::Paths;
use crate::phone::Adb;
use crate::phone::discovery::{self, PairingCode};

/// How long the PC waits for the phone to scan the QR code.
const PAIR_TIMEOUT: Duration = Duration::from_secs(120);
/// Edge of one QR module in points.
const QR_MODULE: f32 = 5.5;

/// Everything the panel needs from the app for one frame.
pub struct PairEnv<'a> {
    pub lang: UiLanguage,
    pub connected: bool,
    pub config: &'a Config,
    pub paths: &'a Paths,
    pub hooks: &'a Hooks,
}

/// A running pairing attempt.
struct Run {
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<(), String>>>>,
    started: Instant,
    /// True for the six-digit-code form, false for the QR flow.
    by_code: bool,
}

/// The QR matrix, row by row.
struct Qr {
    width: usize,
    dark: Vec<bool>,
}

/// State of the pairing panel.
#[derive(Default)]
pub struct Pairing {
    code: Option<PairingCode>,
    qr: Option<Qr>,
    run: Option<Run>,
    addr: String,
    six: String,
    /// Last outcome: `Ok` = paired, `Err` = the i18n key of a plain sentence.
    outcome: Option<Result<(), &'static str>>,
}

impl Pairing {
    pub fn ui(&mut self, ui: &mut Ui, env: &PairEnv, out: &mut Vec<Command>) {
        self.poll(out);
        let l = env.lang;
        egui::CollapsingHeader::new(theme::section(t(l, "pair.title")))
            .id_salt("pairing")
            .default_open(!env.connected)
            .show(ui, |ui| {
                if env.connected {
                    ui.label(theme::muted(t(l, "pair.connected_hint")));
                }
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_max_width((ui.available_width() - 230.0).max(240.0));
                        self.steps(ui, l);
                        self.controls(ui, env);
                    });
                    ui.add_space(8.0);
                    self.qr_view(ui, env);
                    if !self.qr_running() {
                        qr_placeholder(ui, l);
                    }
                });
                ui.add_space(4.0);
                self.code_form(ui, env);
            });
    }

    fn steps(&self, ui: &mut Ui, l: UiLanguage) {
        for (n, key) in ["pair.step1", "pair.step2", "pair.step3", "pair.step4"].iter().enumerate() {
            ui.horizontal_top(|ui| {
                theme::step_badge(ui, n + 1, false);
                ui.add(egui::Label::new(t(l, key)).wrap());
            });
        }
        ui.label(theme::hint(t(l, "pair.same_wifi")));
    }

    /// Start / cancel button and the status line.
    fn controls(&mut self, ui: &mut Ui, env: &PairEnv) {
        let l = env.lang;
        match &self.run {
            Some(run) if !run.by_code => {
                let left = PAIR_TIMEOUT.saturating_sub(run.started.elapsed()).as_secs();
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(16.0).color(ACCENT));
                    ui.label(format!("{} ({left} {})", t(l, "pair.waiting"), t(l, "unit.sec")));
                });
                if theme::button(ui, t(l, "common.cancel")).clicked() {
                    run.cancel.store(true, Ordering::Relaxed);
                }
            }
            _ => {
                if ui
                    .add_enabled(
                        self.run.is_none(),
                        egui::Button::new(theme::bold(t(l, "pair.start")).color(theme::ON_ACCENT)).fill(ACCENT),
                    )
                    .clicked()
                {
                    self.start_qr(ui.ctx(), env);
                }
                self.outcome_line(ui, l);
            }
        }
    }

    fn outcome_line(&self, ui: &mut Ui, l: UiLanguage) {
        match &self.outcome {
            Some(Ok(())) => {
                ui.label(egui::RichText::new(t(l, "pair.done")).color(GREEN));
            }
            Some(Err(key)) => {
                ui.add(egui::Label::new(RichText::new(t(l, key)).color(RED)).wrap());
            }
            None => {}
        }
    }

    /// Fallback: ip:port + six-digit code.
    fn code_form(&mut self, ui: &mut Ui, env: &PairEnv) {
        let l = env.lang;
        egui::CollapsingHeader::new(t(l, "pair.code_title")).id_salt("pair-code").show(ui, |ui| {
            ui.label(theme::hint(t(l, "pair.code_hint")));
            ui.horizontal(|ui| {
                let addr = TextEdit::singleline(&mut self.addr).hint_text(theme::muted("192.168.1.20:37215"));
                ui.add(addr.desired_width(170.0));
                let six = TextEdit::singleline(&mut self.six).hint_text(theme::muted("123456")).char_limit(6);
                ui.add(six.desired_width(90.0));
                let busy = self.run.is_some();
                let ready = !self.addr.trim().is_empty() && self.six.trim().len() == 6;
                if ui.add_enabled(ready && !busy, egui::Button::new(t(l, "pair.pair"))).clicked() {
                    self.start_code(ui.ctx(), env);
                }
            });
            if self.run.as_ref().is_some_and(|r| r.by_code) {
                ui.add(egui::Spinner::new().size(16.0).color(ACCENT));
            }
        });
    }

    /// A QR attempt is running: the computer is listening, so the code can be scanned.
    fn qr_running(&self) -> bool {
        self.run.as_ref().is_some_and(|run| !run.by_code)
    }

    fn qr_view(&mut self, ui: &mut Ui, env: &PairEnv) {
        if !self.qr_running() {
            return;
        }
        if self.code.is_none() {
            self.new_code(env);
        }
        let Some(qr) = &self.qr else { return };
        let quiet = 2.0;
        let side = (qr.width as f32 + quiet * 2.0) * QR_MODULE;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 6.0, theme::QR_LIGHT);
        let origin = rect.min + Vec2::splat(quiet * QR_MODULE);
        for (i, dark) in qr.dark.iter().enumerate() {
            if !*dark {
                continue;
            }
            let (x, y) = ((i % qr.width) as f32, (i / qr.width) as f32);
            let min = origin + Vec2::new(x, y) * QR_MODULE;
            painter.rect_filled(egui::Rect::from_min_size(min, Vec2::splat(QR_MODULE + 0.4)), 0.0, theme::QR_DARK);
        }
    }

    fn new_code(&mut self, env: &PairEnv) {
        let code = (env.hooks.pairing_code)();
        self.qr = qrcode::QrCode::new(code.qr_payload().as_bytes()).ok().map(|q| Qr {
            width: q.width(),
            dark: q.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect(),
        });
        self.code = Some(code);
    }

    fn adb(env: &PairEnv) -> Result<Adb, &'static str> {
        Adb::locate(env.config.phone.adb_path.as_deref(), &env.paths.tools_dir).map(Adb::new).ok_or("pair.no_adb")
    }

    fn start_qr(&mut self, ctx: &Context, env: &PairEnv) {
        self.outcome = None;
        let adb = match Self::adb(env) {
            Ok(a) => a,
            Err(e) => {
                self.outcome = Some(Err(e));
                return;
            }
        };
        if self.code.is_none() {
            self.new_code(env);
        }
        let Some(code) = self.code.clone() else { return };
        self.spawn(ctx, false, move |cancel| discovery::wait_and_pair(&adb, &code, PAIR_TIMEOUT, cancel));
    }

    fn start_code(&mut self, ctx: &Context, env: &PairEnv) {
        self.outcome = None;
        let adb = match Self::adb(env) {
            Ok(a) => a,
            Err(e) => {
                self.outcome = Some(Err(e));
                return;
            }
        };
        let (addr, six) = (self.addr.trim().to_string(), self.six.trim().to_string());
        self.spawn(ctx, true, move |_| discovery::pair_with_code(&adb, &addr, &six));
    }

    fn spawn(
        &mut self,
        ctx: &Context,
        by_code: bool,
        job: impl FnOnce(&AtomicBool) -> anyhow::Result<()> + Send + 'static,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        self.run = Some(Run { cancel: cancel.clone(), result: result.clone(), started: Instant::now(), by_code });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let r = job(&cancel).map_err(|e| format!("{e:#}"));
            if let Ok(mut slot) = result.lock() {
                *slot = Some(if cancel.load(Ordering::Relaxed) && r.is_err() { Err(String::new()) } else { r });
            }
            ctx.request_repaint();
        });
    }

    /// Collects a finished attempt: reconnect on success, show the error otherwise.
    fn poll(&mut self, out: &mut Vec<Command>) {
        let Some(run) = &self.run else { return };
        let finished = run.result.lock().ok().and_then(|mut r| r.take());
        let Some(result) = finished else {
            // Keep the countdown moving.
            return;
        };
        self.run = None;
        match result {
            Ok(()) => {
                self.outcome = Some(Ok(()));
                self.code = None; // the used code is spent
                self.six.clear();
                out.push(Command::Reconnect);
            }
            // A cancelled attempt leaves no message.
            Err(msg) if msg.is_empty() => self.outcome = None,
            Err(msg) => {
                log::warn!("pairing failed: {msg}");
                self.outcome = Some(Err(failure_key(&msg)));
                self.code = None;
            }
        }
    }

    /// True while a worker is running (the app keeps repainting for the countdown).
    pub fn busy(&self) -> bool {
        self.run.is_some()
    }
}

/// Where the QR code will appear, so the user does not look for one before pressing "Start pairing".
fn qr_placeholder(ui: &mut Ui, l: UiLanguage) {
    let side = 180.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_stroke(rect, theme::radius(), egui::Stroke::new(1.0_f32, theme::LINE), egui::StrokeKind::Inside);
    let galley = ui.painter().layout(
        t(l, "pair.qr_later").to_string(),
        egui::FontId::proportional(13.0),
        theme::MUTED,
        side - 24.0,
    );
    let at = rect.center() - galley.size() / 2.0;
    painter.galley(at, galley, theme::MUTED);
}

/// The plain sentence for a failed pairing; the technical text (adb's output) is only logged.
fn failure_key(detail: &str) -> &'static str {
    let d = detail.to_ascii_lowercase();
    if d.contains("did not scan the code in time") {
        "pair.err_timeout"
    } else if d.contains("ip address and port") {
        "pair.err_address"
    } else if d.contains("six digits") {
        "pair.err_code"
    } else {
        "pair.failed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_failures_get_a_plain_reason() {
        let timeout = "The phone did not scan the code in time. On the phone open Settings";
        assert_eq!(failure_key(timeout), "pair.err_timeout");
        assert_eq!(
            failure_key("Enter the IP address and port shown on the phone's pairing screen"),
            "pair.err_address"
        );
        assert_eq!(
            failure_key("The pairing code is the six digits shown on the phone's pairing screen."),
            "pair.err_code"
        );
        assert_eq!(failure_key("Pairing did not work (adb said: error: protocol fault)."), "pair.failed");
    }

    /// The QR code is drawn only once the computer listens; before that a placeholder says where it will appear.
    #[test]
    fn the_qr_code_appears_only_after_start() {
        let mut pairing = Pairing::default();
        assert!(!pairing.qr_running());
        pairing.run =
            Some(Run { cancel: Arc::default(), result: Arc::default(), started: Instant::now(), by_code: true });
        assert!(!pairing.qr_running(), "a six-digit-code attempt shows no QR code");
        pairing.run.as_mut().unwrap().by_code = false;
        assert!(pairing.qr_running());
    }
}
