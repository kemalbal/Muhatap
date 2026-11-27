//! Settings > Updates and the "new version" banner of the main window.
//!
//! Checks are anonymous (the repository is public), so there is nothing to enter. The switches belong to the settings
//! draft (saved with the form); "Check now" uses them as they stand on screen. A failed check shows only here: the
//! banner shows an offer, the install progress and install failures, nothing the user cannot act on.

use eframe::egui::{self, RichText, Ui};
use semver::Version;

use super::i18n::t;
use super::settings::field;
use super::theme::{self, ACCENT, GREEN, RED};
use crate::config::UiLanguage;
use crate::core::AppState;
use crate::setup::download::DownloadState;
use crate::update::{CheckError, Found, InstallState, Restart, Status, UpdateSettings, Updater};

/// Nothing is installed or restarted while this is true: a card is up (its note may not be saved yet), or a call is
/// ringing or going on, also behind a card the user closed (closing only hides it while the call lasts).
pub fn call_open(st: &AppState) -> bool {
    !st.cards.is_empty() || st.call_in_progress
}

/// The update part of the settings form.
#[derive(Default)]
pub struct UpdatePanel {
    /// "Return to previous version" was pressed; the confirmation is showing.
    confirm_revert: bool,
}

impl UpdatePanel {
    /// Draws the section. `draft` is the form's `[update]` settings.
    pub fn ui(&mut self, ui: &mut Ui, l: UiLanguage, draft: &mut UpdateSettings, updater: Option<&Updater>) {
        theme::panel(ui, |ui| {
            ui.label(theme::section(t(l, "upd.title")));
            field(ui, t(l, "upd.installed"), |ui| {
                ui.label(env!("CARGO_PKG_VERSION"));
            });
            let Some(updater) = updater else {
                ui.label(theme::hint(t(l, "upd.unavailable")));
                return;
            };
            let st = updater.status();
            if let Some(v) = &st.rolled_back {
                ui.label(RichText::new(t(l, "upd.rolled_back").replace("{v}", v)).color(RED));
            }
            ui.label(theme::hint(t(l, "upd.hint")));
            ui.add_space(4.0);
            ui.checkbox(&mut draft.auto_check, t(l, "upd.auto"));
            ui.checkbox(&mut draft.beta, t(l, "upd.beta"));
            ui.horizontal(|ui| {
                if ui.add_enabled(!st.checking, egui::Button::new(t(l, "upd.check_now"))).clicked() {
                    updater.check_now(*draft);
                }
                if st.checking {
                    ui.spinner();
                    ui.label(theme::muted(t(l, "upd.checking")));
                }
            });
            last_check_line(ui, l, &st);
            if st.protected && st.available().is_some() {
                ui.label(RichText::new(t(l, "upd.err_protected")).color(RED));
            }
            self.revert_row(ui, l, &st, updater);
        });
    }

    /// "Return to previous version", while the previous exes are still kept; asks before doing it.
    fn revert_row(&mut self, ui: &mut Ui, l: UiLanguage, st: &Status, updater: &Updater) {
        if st.revert_failed {
            ui.label(RichText::new(t(l, "upd.revert_failed")).color(RED));
        }
        let busy = matches!(st.install, InstallState::Running(_) | InstallState::Installed(_));
        if !st.can_revert || busy {
            self.confirm_revert = false;
            return;
        }
        ui.add_space(4.0);
        if !self.confirm_revert {
            let label = match &st.previous {
                Some(v) => t(l, "upd.revert_to").replace("{v}", &v.to_string()),
                None => t(l, "upd.revert").to_string(),
            };
            ui.horizontal_wrapped(|ui| {
                if ui.button(label).clicked() {
                    self.confirm_revert = true;
                }
                ui.label(theme::hint(t(l, "upd.revert_hint")));
            });
            return;
        }
        ui.label(RichText::new(t(l, "upd.revert_confirm")).color(ACCENT));
        ui.horizontal(|ui| {
            if ui.button(t(l, "upd.revert_yes")).clicked() {
                updater.revert();
                self.confirm_revert = false;
            }
            if ui.button(t(l, "common.cancel")).clicked() {
                self.confirm_revert = false;
            }
        });
    }
}

/// "Last check: <time> · <result>".
fn last_check_line(ui: &mut Ui, l: UiLanguage, st: &Status) {
    let Some(when) = st.last_check else {
        ui.label(theme::muted(t(l, "upd.never")));
        return;
    };
    let (color, text) = match &st.last {
        Some(Ok(Found::Newer(c))) => (ACCENT, t(l, "upd.newer").replace("{v}", &c.version.to_string())),
        Some(Ok(Found::UpToDate { latest: Some(v) })) => {
            (GREEN, t(l, "upd.up_to_date_latest").replace("{v}", &v.to_string()))
        }
        Some(Ok(Found::UpToDate { latest: None })) => (GREEN, t(l, "upd.up_to_date").into()),
        Some(Err(e)) => (RED, error_text(l, e)),
        None => (theme::MUTED, String::new()),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(theme::hint(format!("{} {}", t(l, "upd.last_check"), when.format("%d.%m.%Y %H:%M"))));
        ui.label(RichText::new(text).color(color));
    });
}

/// A check or install error in plain words of the user's language; the technical detail is in the log.
pub fn error_text(l: UiLanguage, e: &CheckError) -> String {
    match e {
        CheckError::RateLimited { until } => t(l, "upd.err_rate").replace("{time}", &until.format("%H:%M").to_string()),
        CheckError::RepositoryNotFound => t(l, "upd.err_not_found").into(),
        CheckError::Network(_) => t(l, "upd.err_network").into(),
        CheckError::Http(code) => t(l, "upd.err_http").replace("{code}", &code.to_string()),
        CheckError::BadAnswer(_) => t(l, "upd.err_answer").into(),
        CheckError::ChecksumMismatch(name) => t(l, "upd.err_checksum").replace("{v}", name),
        CheckError::ProtectedFolder => t(l, "upd.err_protected").into(),
    }
}

/// The main window's line about a new version: offer, progress, result.
#[derive(Default)]
pub struct Banner {
    /// "Later" was pressed for this version; a newer one shows again.
    dismissed: Option<Version>,
    /// The note about an update that was rolled back at this start was closed.
    rollback_closed: bool,
}

impl Banner {
    /// `call_open`: a call card is up, so nothing is installed or restarted now.
    pub fn ui(&mut self, ui: &mut Ui, l: UiLanguage, updater: &Updater, call_open: bool) {
        let st = updater.status();
        // "Later" hides the offer and a failed install of that version alike.
        let hidden = st.available().is_some_and(|c| self.dismissed.as_ref() == Some(&c.version));
        match &st.install {
            InstallState::Running(p) => {
                let step = match p.state() {
                    DownloadState::Verifying => t(l, "upd.verifying"),
                    DownloadState::Extracting => t(l, "upd.installing"),
                    _ => t(l, "upd.downloading"),
                };
                bar(ui, |ui| {
                    ui.spinner();
                    ui.label(step);
                    let mut pb = egui::ProgressBar::new(p.fraction().unwrap_or(0.0)).desired_width(220.0);
                    if p.fraction().is_some() {
                        pb = pb.show_percentage();
                    }
                    ui.add(pb);
                });
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
            }
            InstallState::Installed(restart) => {
                let text = match (restart, call_open) {
                    (Restart::Update(v), true) => t(l, "upd.installed_wait").replace("{v}", &v.to_string()),
                    (Restart::Update(v), false) => t(l, "upd.restarting").replace("{v}", &v.to_string()),
                    (Restart::Revert { .. }, true) => t(l, "upd.reverting_wait").into(),
                    (Restart::Revert { .. }, false) => t(l, "upd.reverting").into(),
                };
                bar(ui, |ui| {
                    ui.label(RichText::new(text).color(GREEN));
                });
            }
            // Hidden with "Later", or stale because a later check no longer offers a release.
            InstallState::Failed { .. } if hidden || st.available().is_none() => {}
            InstallState::Failed { error, .. } => {
                let mut retry = false;
                let mut close = false;
                let why = error.as_ref().map_or_else(|| t(l, "upd.err_install").to_string(), |e| error_text(l, e));
                // Trying again cannot help while the folder is protected.
                let can_retry = !matches!(error, Some(CheckError::ProtectedFolder));
                bar(ui, |ui| {
                    ui.label(RichText::new(format!("{}: {why}", t(l, "upd.failed"))).color(RED));
                    if can_retry {
                        retry = ui.add_enabled(!call_open, egui::Button::new(t(l, "common.retry"))).clicked();
                    }
                    close = ui.button(t(l, "upd.later")).clicked();
                });
                if retry {
                    updater.install();
                }
                if close {
                    self.dismissed = st.available().map(|c| c.version.clone());
                }
            }
            InstallState::Idle => {
                if let Some(v) = st.rolled_back.as_deref().filter(|_| !self.rollback_closed) {
                    bar(ui, |ui| {
                        ui.label(RichText::new(t(l, "upd.rolled_back").replace("{v}", v)).color(RED));
                        self.rollback_closed = ui.button(t(l, "upd.ok")).clicked();
                    });
                }
                // A release that was rolled back is not offered again; the note above says what happened.
                let Some(c) = st.offer() else { return };
                if hidden {
                    return;
                }
                let mut install = false;
                let mut later = false;
                bar(ui, |ui| {
                    let what = if c.beta { "upd.banner_beta" } else { "upd.banner" };
                    ui.label(theme::bold(t(l, what).replace("{v}", &c.version.to_string())).color(ACCENT));
                    if !st.protected {
                        let btn =
                            egui::Button::new(theme::bold(t(l, "upd.update")).color(theme::ON_ACCENT)).fill(ACCENT);
                        let resp = ui.add_enabled(!call_open, btn);
                        let resp =
                            if call_open { resp.on_disabled_hover_text(t(l, "upd.not_during_call")) } else { resp };
                        install = resp.clicked();
                    }
                    if !c.page.is_empty() {
                        ui.hyperlink_to(t(l, "upd.notes"), &c.page);
                    }
                    later = ui.button(t(l, "upd.later")).clicked();
                });
                let hint = if st.protected {
                    t(l, "upd.err_protected")
                } else if call_open {
                    t(l, "upd.not_during_call")
                } else {
                    t(l, "upd.what_happens")
                };
                ui.label(theme::hint(hint));
                if install {
                    updater.install();
                }
                if later {
                    self.dismissed = Some(c.version.clone());
                }
            }
        }
    }
}

/// A one-line box for the banner.
fn bar(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(theme::BOX)
        .corner_radius(theme::radius())
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(add);
        });
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;
    use crate::update::release::{Asset, Candidate};
    use crate::update::{Source, Timing};

    const OFF: UpdateSettings = UpdateSettings { auto_check: false, beta: true };

    /// An updater that asks a dead local address and never checks by itself.
    fn updater(install_dir: Option<&Path>) -> Updater {
        let timing = Timing { first_check: Duration::from_secs(3600), confirm_after: Duration::from_secs(3600) };
        let source = Source::local("http://127.0.0.1:9");
        Updater::start_with(
            source,
            install_dir.map(Path::to_path_buf),
            Version::new(0, 1, 0),
            OFF,
            timing,
            Arc::new(|| {}),
        )
    }

    fn candidate() -> Candidate {
        let asset = |name: &str| Asset {
            name: name.into(),
            url: format!("http://127.0.0.1:9/o/r/releases/download/v0.2.0-beta.1/{name}"),
            size: 1,
        };
        Candidate {
            version: Version::parse("0.2.0-beta.1").unwrap(),
            tag: "v0.2.0-beta.1".into(),
            beta: true,
            page: String::new(),
            zip: asset("Muhatap-0.2.0-beta.1-windows-x64.zip"),
            sha256: asset("Muhatap-0.2.0-beta.1-windows-x64.zip.sha256"),
        }
    }

    fn wait_for(updater: &Updater, what: &str, ok: impl Fn(&Status) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ok(&updater.status()) {
            assert!(Instant::now() < end, "timed out waiting for {what}: {:?}", updater.status());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    struct Panel {
        panel: UpdatePanel,
        draft: UpdateSettings,
        updater: Updater,
        fonts: bool,
    }

    fn panel_harness(updater: Updater) -> Harness<'static, Panel> {
        let w = Panel { panel: UpdatePanel::default(), draft: OFF, updater, fonts: false };
        Harness::builder().with_size(egui::vec2(900.0, 700.0)).build_state(
            |ctx, w: &mut Panel| {
                if !w.fonts {
                    theme::install_fonts(ctx);
                    theme::apply(ctx);
                    w.fonts = true;
                    ctx.request_repaint();
                    return;
                }
                let Panel { panel, draft, updater, .. } = w;
                egui::CentralPanel::default().show(ctx, |ui| panel.ui(ui, UiLanguage::Tr, draft, Some(updater)));
            },
            w,
        )
    }

    struct BannerWorld {
        banner: Banner,
        updater: Updater,
        call_open: bool,
        fonts: bool,
    }

    fn banner_harness(updater: Updater, call_open: bool) -> Harness<'static, BannerWorld> {
        let w = BannerWorld { banner: Banner::default(), updater, call_open, fonts: false };
        Harness::builder().with_size(egui::vec2(900.0, 300.0)).build_state(
            |ctx, w: &mut BannerWorld| {
                if !w.fonts {
                    theme::install_fonts(ctx);
                    theme::apply(ctx);
                    w.fonts = true;
                    ctx.request_repaint();
                    return;
                }
                let BannerWorld { banner, updater, call_open, .. } = w;
                egui::CentralPanel::default().show(ctx, |ui| banner.ui(ui, UiLanguage::Tr, updater, *call_open));
            },
            w,
        )
    }

    /// No token box any more: "Check now" works right away and a failure is told plainly in the settings.
    #[test]
    fn the_settings_check_anonymously_and_report_plainly() {
        let mut h = panel_harness(updater(None));
        h.run_steps(3);
        assert!(h.query_by_role(egui::accesskit::Role::PasswordInput).is_none(), "no token field");
        assert!(h.query_by_label_contains("Token'ı kaydet").is_none() && h.query_by_label("GitHub token").is_none());
        h.get_by_label("Şimdi denetle").click();
        h.run_steps(1);
        wait_for(&h.state().updater, "the manual check", |s| s.last.is_some() && !s.checking);
        h.run_steps(2);
        h.get_by_label_contains("Bağlantı yok");
    }

    /// The banner offers the release, keeps the button off during a call and installs only on the click.
    #[test]
    fn the_banner_installs_only_on_the_click_and_never_during_a_call() {
        let u = updater(None);
        u.edit_status(|s| {
            s.last_check = Some(chrono::Local::now());
            s.last = Some(Ok(Found::Newer(candidate())));
        });
        let mut h = banner_harness(u, true);
        h.run_steps(3);
        h.get_by_label_contains("Yeni beta sürümü var: 0.2.0-beta.1");
        h.get_by_label_contains("Görüşme sürerken güncelleme yapılmaz");
        h.get_by_label("Güncelle").click();
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(100));
        assert!(matches!(h.state().updater.status().install, InstallState::Idle), "no install during a call");

        h.state_mut().call_open = false;
        h.run_steps(2);
        assert!(matches!(h.state().updater.status().install, InstallState::Idle), "nothing happens before the click");
        h.get_by_label("Güncelle").click();
        h.run_steps(2);
        // The worker tries (and fails: the program folder is unknown): the click is what started it.
        wait_for(&h.state().updater, "the install attempt", |s| matches!(s.install, InstallState::Failed { .. }));
        h.run_steps(2);
        h.get_by_label_contains("Güncelleme kurulamadı");
        assert!(h.query_by_label_contains("unknown").is_none(), "no technical text in the banner");
        h.get_by_label("Sonra").click();
        h.run_steps(2);
        assert!(h.query_by_label_contains("Güncelleme kurulamadı").is_none(), "Later hides the failure");
        assert!(h.query_by_label("Güncelle").is_none(), "and the offer of that version");
    }

    /// A failed check stays in the settings: the banner shows nothing for it.
    #[test]
    fn check_failures_never_reach_the_banner() {
        let u = updater(None);
        let until = chrono::Local::now() + chrono::Duration::minutes(30);
        u.edit_status(|s| {
            s.last_check = Some(chrono::Local::now());
            s.last = Some(Err(CheckError::RateLimited { until }));
        });
        let mut h = banner_harness(u, false);
        h.run_steps(3);
        assert!(h.query_by_label_contains("GitHub").is_none());
        assert!(h.query_by_label("Sonra").is_none());
    }

    /// A program folder Muhatap cannot write: the offer stays, the Update button is replaced by the explanation.
    #[test]
    fn a_protected_folder_is_explained_instead_of_offering_the_button() {
        let u = updater(None);
        u.edit_status(|s| {
            s.last_check = Some(chrono::Local::now());
            s.last = Some(Ok(Found::Newer(candidate())));
            s.protected = true;
        });
        let mut h = banner_harness(u, false);
        h.run_steps(3);
        h.get_by_label_contains("Yeni beta sürümü var");
        assert!(h.query_by_label("Güncelle").is_none());
        h.get_by_label_contains("korumalı bir klasörde");
    }

    /// "Return to previous version" asks first; Cancel changes nothing, Yes puts the previous exes back.
    #[test]
    fn return_to_previous_version_asks_before_it_acts() {
        let dir = tempfile::tempdir().unwrap();
        for (name, data) in [("muhatap.exe", b"new".as_slice()), ("muhatap.exe.old", b"old")] {
            std::fs::write(dir.path().join(name), data).unwrap();
        }
        let mut h = panel_harness(updater(Some(dir.path())));
        h.run_steps(3);
        h.get_by_label("Önceki sürüme dön").click();
        h.run_steps(2);
        h.get_by_label_contains("önceki sürümle yeniden açılacak");
        h.get_by_label("İptal").click();
        h.run_steps(2);
        assert_eq!(std::fs::read(dir.path().join("muhatap.exe")).unwrap(), b"new", "Cancel changes nothing");

        h.get_by_label("Önceki sürüme dön").click();
        h.run_steps(2);
        h.get_by_label("Evet, geri dön").click();
        h.run_steps(2);
        wait_for(&h.state().updater, "the revert", |s| matches!(s.install, InstallState::Installed(_)));
        assert_eq!(std::fs::read(dir.path().join("muhatap.exe")).unwrap(), b"old");
        h.run_steps(2);
        assert!(h.query_by_label("Önceki sürüme dön").is_none(), "nothing left to put back");
    }

    /// update-release.6: after a rollback the banner says so and does not offer the release that just failed; a newer
    /// one is offered again.
    #[test]
    fn the_banner_reports_a_rollback_instead_of_offering_that_release_again() {
        let u = updater(None);
        u.edit_status(|s| {
            s.rolled_back = Some("0.2.0-beta.1".into());
            s.last_check = Some(chrono::Local::now());
            s.last = Some(Ok(Found::Newer(candidate())));
        });
        let mut h = banner_harness(u, false);
        h.run_steps(3);
        h.get_by_label_contains("0.2.0-beta.1 sürümüne güncelleme açılışta başarısız oldu");
        assert!(h.query_by_label("Güncelle").is_none(), "the failed release is not offered again");
        assert!(h.query_by_label_contains("Yeni beta sürümü var").is_none());
        h.get_by_label("Tamam").click();
        h.run_steps(2);
        assert!(h.query_by_label_contains("başarısız oldu").is_none(), "the note can be closed");
        assert!(h.query_by_label("Güncelle").is_none(), "and the offer stays away");

        let mut newer = candidate();
        newer.version = Version::parse("0.2.0-beta.2").unwrap();
        h.state().updater.edit_status(|s| s.last = Some(Ok(Found::Newer(newer))));
        h.run_steps(2);
        h.get_by_label_contains("Yeni beta sürümü var: 0.2.0-beta.2");
        h.get_by_label("Güncelle");
    }

    /// update-release.0: a call behind a closed card still counts as open, so nothing installs or restarts.
    #[test]
    fn a_call_behind_a_closed_card_still_holds_updates_back() {
        use crate::config::Config;
        use crate::core::{Command, Core, SimulatedCall};
        use crate::paths::Paths;

        let mut st = AppState::new(Config::default());
        assert!(!call_open(&st));
        st.call_in_progress = true;
        assert!(call_open(&st), "no card on screen, but the call goes on");

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        let mut cfg = Config::default();
        cfg.phone.enabled = false;
        let core = Core::start(cfg, paths, Arc::new(|| {}));
        let state = core.state();
        let wait = |what: &str, ok: &dyn Fn(&AppState) -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !ok(&state.lock().unwrap()) {
                assert!(Instant::now() < end, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait("loading", &|s| !s.loading);
        // An outgoing demo call that is not answered rings for a few seconds.
        let call = SimulatedCall { number: "+905550000001".into(), outgoing: true, answered: false, audio: None };
        core.send(Command::Simulate(call));
        wait("the demo card", &|s| !s.cards.is_empty());
        let id = state.lock().unwrap().cards[0].id;
        core.send(Command::CloseCard { card: id });
        wait("the card to be hidden", &|s| s.cards.is_empty());
        assert!(call_open(&state.lock().unwrap()), "the hidden call still holds the update back");
        wait("the call to end", &|s| !s.call_in_progress);
        assert!(!call_open(&state.lock().unwrap()));
    }

    #[test]
    fn a_rollback_is_reported_in_the_settings() {
        let u = updater(None);
        u.edit_status(|s| s.rolled_back = Some("0.2.0-beta.2".into()));
        let mut h = panel_harness(u);
        h.run_steps(3);
        h.get_by_label_contains("0.2.0-beta.2 sürümüne güncelleme");
    }

    #[test]
    fn errors_read_plainly() {
        use chrono::TimeZone;
        let until = chrono::Local.with_ymd_and_hms(2026, 11, 26, 14, 30, 0).unwrap();
        let rate = CheckError::RateLimited { until };
        assert_eq!(
            error_text(UiLanguage::En, &rate),
            "GitHub request limit reached; Muhatap will try again after 14:30"
        );
        assert!(error_text(UiLanguage::Tr, &rate).contains("14:30"));
        assert_eq!(error_text(UiLanguage::En, &CheckError::RepositoryNotFound), "Repository not found on GitHub");
        assert!(
            error_text(UiLanguage::En, &CheckError::Network("dns error: os error 11001".into()))
                .starts_with("No connection")
        );
        assert!(!error_text(UiLanguage::Tr, &CheckError::Network("dns error".into())).contains("dns"), "no raw detail");
        assert!(
            !error_text(UiLanguage::Tr, &CheckError::BadAnswer("expected value at line 1".into())).contains("line")
        );
        assert!(
            error_text(UiLanguage::Tr, &CheckError::ChecksumMismatch("a.zip".into())).contains("hiçbir şey kurulmadı")
        );
        assert!(error_text(UiLanguage::Tr, &CheckError::Http(502)).contains("502"));
    }
}
