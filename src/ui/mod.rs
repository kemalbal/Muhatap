//! The desktop app (egui/eframe).
//!
//! Windows:
//! - Main window "Muhatap": a compact header (name, version, a phone pill and a transcription pill), then three
//!   tabs. **Kişiler** (the contact list) is shown whenever the app opens; **Telefon** says in one sentence what the
//!   phone connection is doing and what fixes it, with the setup downloads, pairing (QR code or six-digit code), a
//!   test call and the folded activity log; **Ayarlar** holds the settings. A first start shows the setup questions
//!   (language, line of work, phone, downloads, start at sign-in) instead of the tabs.
//! - Caller card: a separate always-on-top viewport at the top centre of the screen, shown while there are cards.
//!   Several cards stack (newest on top).
//! - "Listeyi içe aktar" ([`import`]): a dialog over the main window that maps the user's own CSV to the contact
//!   settings. It opens from the list's welcome panel, from Settings > Kişi listesi, or by dropping a CSV file on the
//!   window.
//!
//! The UI never blocks: it reads a snapshot of [`AppState`] each frame and sends [`Command`]s through a [`Backend`]
//! (the real [`Core`], or a fake one in `examples/ui_preview.rs`).
//!
//! OWNER: ui agent.

pub mod autostart;
pub mod card;
pub mod i18n;
pub mod import;
pub mod list;
pub mod pairing;
pub mod player;
pub mod recordings;
pub mod settings;
pub mod setup_wizard;
pub mod theme;
#[cfg(windows)]
mod tray;
pub mod updates;
#[cfg(windows)]
mod winicon;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use eframe::egui;
use eframe::egui::{Color32, Context, RichText, ScrollArea, Ui, ViewportBuilder, ViewportCommand};

use self::card::{CardEnv, CardsUi};
use self::i18n::t;
use self::import::{ImportDialog, ImportEnv};
use self::list::{ListEnv, ListUi};
use self::pairing::{PairEnv, Pairing};
use self::settings::{SettingsEnv, SettingsForm};
use self::setup_wizard::{Download, Probe, Wizard, WizardEnv};
use self::theme::{ACCENT, BOX, GREEN, MUTED, RED, WARN};
use self::updates::Banner;
use crate::config::{Config, EngineChoice, Profile, UiLanguage};
use crate::core::{AppState, Command, Connection, Core, EngineState, SimulatedCall};
use crate::paths::Paths;
use crate::phone::discovery::PairingCode;
use crate::setup::catalog::{self, EngineVariant, ModelInfo};
use crate::setup::download::{Progress, Task};
use crate::update::{InstallState, Updater};

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Start a simulated call right away (needs no phone).
    pub demo: bool,
    /// Stereo WAV for the demo's live transcript.
    pub demo_audio: Option<std::path::PathBuf>,
    /// Start minimised (autostart at login).
    pub minimized: bool,
    /// The setup was never finished (`setup_done` is not set): the wizard asks the setup questions first.
    pub first_run: bool,
}

/// What the UI needs from the orchestrator: a state to read and commands to send.
pub trait Backend: Send {
    fn state(&self) -> Arc<Mutex<AppState>>;
    fn send(&self, cmd: Command);
}

impl Backend for Core {
    fn state(&self) -> Arc<Mutex<AppState>> {
        Core::state(self)
    }

    fn send(&self, cmd: Command) {
        Core::send(self, cmd);
    }
}

/// A download job as handed to [`Task::spawn`].
pub type JobFn = Box<dyn FnOnce(&Progress, &AtomicBool) -> Result<()> + Send>;

/// Builds the backend inside eframe's creation callback; the last argument wakes the UI.
pub type BackendFactory = Box<dyn FnOnce(Config, Paths, Arc<dyn Fn() + Send + Sync>) -> Box<dyn Backend>>;

/// Tabs of the main window, in their order on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MainTab {
    /// The contact list: the useful screen with or without a phone, so the app always opens here.
    #[default]
    Contacts,
    /// Connection status, setup downloads, pairing, test call and the activity log.
    Phone,
    /// Every archived call: play, transcript, folder.
    Recordings,
    Settings,
}

/// Everything the UI asks of the outside world besides commands, as plain function pointers so a preview or a test can
/// substitute fakes.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// Which components are installed.
    pub probe: fn(&Paths, &Config) -> Probe,
    /// The speech models on offer.
    pub models: fn() -> Vec<ModelInfo>,
    /// NVIDIA GPU detection (slow: runs on a thread).
    pub has_nvidia_gpu: fn() -> bool,
    /// A fresh QR pairing code.
    pub pairing_code: fn() -> PairingCode,
    /// Starts a background download job.
    pub spawn: fn(String, JobFn) -> Arc<Task>,
    /// Makes Windows' start-at-sign-in entry match the flag ([`autostart::ensure`]); a preview must not touch it.
    pub autostart: fn(bool) -> Result<()>,
    /// The tab shown at start.
    pub start_tab: MainTab,
    /// Starts the missing downloads with the first frame. Only the preview's download scenes set it, since a click
    /// cannot be simulated there; the app itself waits for the user's click.
    pub start_downloads: bool,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            probe: Probe::detect,
            models: catalog::models,
            has_nvidia_gpu: catalog::has_nvidia_gpu,
            pairing_code: PairingCode::generate,
            spawn: |label, job| Task::spawn(label, job),
            autostart: autostart::ensure,
            start_tab: MainTab::Contacts,
            start_downloads: false,
        }
    }
}

/// Switches the interface language. A profile that is still exactly a built-in preset follows the language, so the
/// card's buttons do not stay in the old one; a profile the user edited is left alone.
pub(crate) fn set_language(config: &mut Config, lang: UiLanguage) {
    let old = config.ui_language;
    config.ui_language = lang;
    if let Some(id) = config.profile.preset_id()
        && Profile::preset(id, old).as_ref() == Some(&config.profile)
        && let Some(preset) = Profile::preset(id, lang)
    {
        config.profile = preset;
    }
}

/// The speech settings a first start gives each interface language: Turkish speech with its prompt for Turkish,
/// automatic detection without a prompt for English (an English interface, which every non-Turkish Windows starts
/// in, says nothing about the language of the calls).
fn speech_defaults(lang: UiLanguage) -> (&'static str, &'static str) {
    match lang {
        UiLanguage::Tr => ("tr", crate::config::TURKISH_PROMPT),
        UiLanguage::En => ("auto", ""),
    }
}

/// [`set_language`] for the first start: the speech language and prompt follow too while they still hold one
/// language's defaults. A later switch in Settings leaves them alone; they have their own setting there.
pub(crate) fn set_first_language(config: &mut Config, lang: UiLanguage) {
    set_language(config, lang);
    let t = &mut config.transcription;
    let now = (t.language.as_str(), t.prompt.as_str());
    if [UiLanguage::Tr, UiLanguage::En].into_iter().any(|l| speech_defaults(l) == now) {
        let (language, prompt) = speech_defaults(lang);
        t.language = language.into();
        t.prompt = prompt.into();
    }
}

/// Runs the app until the main window is closed. Starts [`crate::core::Core`] inside eframe's creation callback so
/// the core can request repaints.
pub fn run(config: Config, paths: Paths, opts: RunOptions) -> Result<()> {
    let factory: BackendFactory =
        Box::new(|config, paths, repaint| Box::new(Core::start(config, paths, repaint)) as Box<dyn Backend>);
    run_with(config, paths, opts, Hooks::default(), factory)
}

/// [`run`] with a custom backend and hooks (used by the UI preview).
pub fn run_with(
    mut config: Config,
    paths: Paths,
    opts: RunOptions,
    hooks: Hooks,
    factory: BackendFactory,
) -> Result<()> {
    // A first start follows Windows' display language until the user picks one; nothing is written yet.
    if opts.first_run {
        set_first_language(&mut config, setup_wizard::default_ui_language());
    }
    let native = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("Muhatap")
            .with_icon(theme::app_icon())
            .with_inner_size([780.0, 800.0])
            .with_min_inner_size([560.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Muhatap",
        native,
        Box::new(move |cc| {
            theme::install_fonts(&cc.egui_ctx);
            theme::apply(&cc.egui_ctx);
            let ctx = cc.egui_ctx.clone();
            let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
            let backend = factory(config.clone(), paths.clone(), repaint);
            if opts.demo {
                backend.send(Command::Simulate(SimulatedCall {
                    number: "+905321234567".into(),
                    outgoing: false,
                    answered: true,
                    audio: opts.demo_audio.clone(),
                }));
            }
            Ok(Box::new(MuhatapApp::new(backend, config, paths, hooks, &opts)))
        }),
    )
    .map_err(|e| anyhow!("{e}"))
}

/// The application: owns all UI state.
struct MuhatapApp {
    backend: Box<dyn Backend>,
    state: Arc<Mutex<AppState>>,
    /// The config as last applied.
    config: Config,
    paths: Paths,
    hooks: Hooks,
    tab: MainTab,
    wizard: Wizard,
    pairing: Pairing,
    settings: SettingsForm,
    list: ListUi,
    recordings: recordings::RecordingsUi,
    /// "Listeyi içe aktar" (closed until asked for).
    import: ImportDialog,
    cards: CardsUi,
    models: Vec<ModelInfo>,
    start_minimized: bool,
    /// The window icon still has to be swapped for the resource icon (Windows).
    resource_icon_pending: bool,
    /// Primary monitor size, kept from before the window went to the tray (call cards are placed by it).
    monitor: Option<eframe::egui::Vec2>,
    /// Checks GitHub for new versions; started with the first frame, when the UI can be woken.
    updater: Option<Updater>,
    update_banner: Banner,
    /// The window is closing so the new version can start.
    restarting: bool,
    /// [`AppState::show_requests`] already acted on (a second start asks the window to come forward).
    shown_requests: u64,
    /// Notification-area icon; closing the window hides it there.
    #[cfg(windows)]
    tray: Option<tray::Tray>,
    #[cfg(windows)]
    tray_tried: bool,
    /// [`Hooks::start_downloads`] has been acted on.
    downloads_started: bool,
}

impl MuhatapApp {
    fn new(backend: Box<dyn Backend>, config: Config, paths: Paths, hooks: Hooks, opts: &RunOptions) -> Self {
        // A moved program folder leaves a start-at-sign-in entry that starts nothing; point it here again. Only after
        // the setup: before it, `autostart` is the default (on), and the setup asks first.
        if config.autostart
            && !opts.first_run
            && let Err(e) = (hooks.autostart)(true)
        {
            log::warn!("refreshing the start-at-sign-in entry: {e:#}");
        }
        Self {
            state: backend.state(),
            backend,
            settings: SettingsForm::new(&config),
            wizard: Wizard::new(&hooks, opts.first_run),
            models: (hooks.models)(),
            tab: hooks.start_tab,
            config,
            paths,
            hooks,
            pairing: Pairing::default(),
            list: ListUi::default(),
            recordings: recordings::RecordingsUi::default(),
            import: ImportDialog::default(),
            cards: CardsUi::default(),
            start_minimized: opts.minimized,
            monitor: None,
            updater: None,
            update_banner: Banner::default(),
            restarting: false,
            shown_requests: 0,
            #[cfg(windows)]
            resource_icon_pending: winicon::has_resource_icon(),
            #[cfg(not(windows))]
            resource_icon_pending: false,
            #[cfg(windows)]
            tray: None,
            #[cfg(windows)]
            tray_tried: false,
            downloads_started: false,
        }
    }

    fn lang(&self) -> UiLanguage {
        self.config.ui_language
    }

    /// A copy of the shared state, taken under the lock for as short a time as possible.
    fn snapshot(&self) -> AppState {
        match self.state.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    // -----------------------------------------------------------------------------------------------------------------
    // Main window

    /// Name and version on the left; the phone and transcription pills on the right (a click opens the Phone tab).
    fn header(&mut self, ui: &mut Ui, st: &AppState) {
        let l = self.lang();
        ui.horizontal(|ui| {
            ui.label(theme::bold("Muhatap").size(22.0));
            ui.label(theme::hint(format!("v{}", env!("CARGO_PKG_VERSION"))));
            if self.wizard.first_run_active() {
                return;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Right to left: the transcription pill goes first so the phone pill ends up on its left.
                if self.config.phone.enabled {
                    let (color, text) = speech_pill(&st.engine, self.wizard.progress_percent(), l);
                    if theme::status_pill(ui, color, &text).clicked() {
                        self.tab = MainTab::Phone;
                    }
                }
                let (color, text) = phone_pill(&st.connection, l);
                if theme::status_pill(ui, color, text).clicked() {
                    self.tab = MainTab::Phone;
                }
            });
        });
    }

    /// Something on the Phone tab waits for the user (setup downloads, a connection problem).
    fn phone_attention(&self, st: &AppState) -> Option<Color32> {
        if !self.config.phone.enabled {
            return None;
        }
        if matches!(st.connection, Connection::Failed { .. }) || matches!(st.engine, EngineState::Failed(_)) {
            return Some(RED);
        }
        let waiting = matches!(st.connection, Connection::NeedsAdb) || self.wizard.needed(&self.config, &st.connection);
        waiting.then_some(WARN)
    }

    fn tab_bar(&mut self, ui: &mut Ui, st: &AppState) {
        let l = self.lang();
        let attention = self.phone_attention(st);
        ui.horizontal(|ui| {
            let tabs = [
                (MainTab::Contacts, "tab.contacts"),
                (MainTab::Phone, "tab.phone"),
                (MainTab::Recordings, "tab.recordings"),
                (MainTab::Settings, "tab.settings"),
            ];
            for (tab, key) in tabs {
                if theme::chip(ui, t(l, key), self.tab == tab).clicked() {
                    if tab == MainTab::Recordings && self.tab != tab {
                        self.recordings.reopen();
                    }
                    self.tab = tab;
                }
                if tab == MainTab::Phone
                    && let Some(color) = attention
                {
                    theme::attention_dot(ui, color);
                }
            }
        });
    }

    /// Turns phone use on or off and applies it at once (the phone-less panel).
    fn set_phone_enabled(config: &mut Config, on: bool, out: &mut Vec<Command>) {
        config.phone.enabled = on;
        out.push(Command::ApplyConfig(Box::new(config.clone())));
    }

    /// Shown instead of the status card when the phone is turned off.
    fn phoneless_panel(&mut self, ui: &mut Ui, out: &mut Vec<Command>) {
        let l = self.lang();
        theme::panel(ui, |ui| {
            ui.label(theme::section(t(l, "phoneless.title")));
            ui.label(theme::muted(t(l, "phoneless.desc")));
            ui.add_space(8.0);
            if theme::primary_button(ui, t(l, "phoneless.connect")).clicked() {
                Self::set_phone_enabled(&mut self.config, true, out);
            }
        });
    }

    /// One sentence on what the connection is doing and the one action that fixes it; the engine's state below.
    fn status_card(&mut self, ui: &mut Ui, st: &AppState, out: &mut Vec<Command>) {
        let l = self.lang();
        let card = phone_status(&st.connection, l);
        theme::panel(ui, |ui| {
            ui.horizontal(|ui| {
                theme::attention_dot(ui, card.color);
                ui.label(theme::bold(card.title).size(16.0).color(card.color));
                if let Connection::Connected { serial } = &st.connection {
                    ui.label(theme::hint(serial));
                }
            });
            ui.add(egui::Label::new(card.sentence).wrap());
            if card.pair_hint {
                ui.label(theme::hint(t(l, "phone.pair_hint")));
            }
            if card.retry {
                ui.add_space(4.0);
                if theme::primary_button(ui, t(l, "status.retry_now")).clicked() {
                    out.push(Command::Reconnect);
                }
            }
            self.engine_line(ui, st, out);
        });
    }

    /// A failed speech engine: a plain sentence, "Restart" and, for the GPU build, "Install the processor version".
    fn engine_line(&mut self, ui: &mut Ui, st: &AppState, out: &mut Vec<Command>) {
        let l = self.lang();
        let EngineState::Failed(detail) = &st.engine else { return };
        log::debug!("speech engine failed: {detail}");
        ui.add_space(8.0);
        ui.label(RichText::new(t(l, "phone.engine_failed")).color(RED));
        let cuda = self.wizard.probe().engine_variant == Some(EngineVariant::Cuda12)
            || self.config.transcription.engine == EngineChoice::Cuda;
        let mut install_cpu = false;
        ui.horizontal_wrapped(|ui| {
            if theme::button(ui, t(l, "phone.restart_engine")).clicked() {
                out.push(Command::RestartEngine);
            }
            if cuda {
                install_cpu = theme::button(ui, t(l, "phone.install_cpu")).clicked();
            }
        });
        if install_cpu {
            self.start_download(Download::Engine(EngineVariant::Cpu), &st.connection);
        }
    }

    /// Starts a download in the wizard (from Settings or the engine line); its progress shows on the Phone tab.
    fn start_download(&mut self, what: Download, connection: &Connection) {
        let env = WizardEnv {
            lang: self.config.ui_language,
            connection,
            config: &mut self.config,
            paths: &self.paths,
            hooks: &self.hooks,
        };
        self.wizard.download(what, &env);
        self.tab = MainTab::Phone;
    }

    fn phone_tab(&mut self, ui: &mut Ui, st: &AppState, out: &mut Vec<Command>) {
        let l = self.lang();
        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if self.config.phone.enabled {
                self.status_card(ui, st, out);
            } else {
                self.phoneless_panel(ui, out);
            }
            ui.add_space(8.0);
            if self.wizard.needed(&self.config, &st.connection) {
                let mut env = WizardEnv {
                    lang: l,
                    connection: &st.connection,
                    config: &mut self.config,
                    paths: &self.paths,
                    hooks: &self.hooks,
                };
                self.wizard.ui(ui, &mut env, out);
                ui.add_space(8.0);
            }
            if self.config.phone.enabled && !matches!(st.connection, Connection::NeedsAdb | Connection::Off) {
                let connected = matches!(st.connection, Connection::Connected { .. });
                let penv = PairEnv { lang: l, connected, config: &self.config, paths: &self.paths, hooks: &self.hooks };
                theme::panel(ui, |ui| self.pairing.ui(ui, &penv, out));
                ui.add_space(8.0);
            }
            if self.config.phone.enabled {
                self.demo_row(ui, st, out);
                ui.add_space(8.0);
            }
            self.activity(ui, st);
        });
    }

    /// "Test call": opens a sample call card so the user sees what a call will look like.
    fn demo_row(&mut self, ui: &mut Ui, st: &AppState, out: &mut Vec<Command>) {
        let l = self.lang();
        ui.horizontal_wrapped(|ui| {
            let label = if st.demo_running { t(l, "status.demo_running") } else { t(l, "status.demo") };
            if ui.add_enabled(!st.demo_running, egui::Button::new(label)).clicked() {
                out.push(Command::Simulate(SimulatedCall {
                    number: "+905321234567".into(),
                    outgoing: false,
                    answered: true,
                    audio: None,
                }));
            }
            ui.label(theme::hint(t(l, "status.demo_hint")));
        });
    }

    /// The activity lines, folded: they are details for when something goes wrong, not the tab's main content.
    fn activity(&mut self, ui: &mut Ui, st: &AppState) {
        let l = self.lang();
        egui::CollapsingHeader::new(theme::bold(t(l, "status.activity"))).id_salt("activity").show(ui, |ui| {
            if theme::button(ui, t(l, "set.open_logs")).clicked() {
                card::open_folder(&self.paths.logs_dir);
            }
            egui::Frame::new().fill(BOX).corner_radius(theme::radius()).inner_margin(egui::Margin::same(8)).show(
                ui,
                |ui| {
                    ui.set_width(ui.available_width());
                    ScrollArea::vertical().id_salt("activity-lines").max_height(260.0).stick_to_bottom(true).show(
                        ui,
                        |ui| {
                            if st.activity.is_empty() {
                                ui.label(theme::muted(t(l, "status.no_activity")));
                            }
                            for (line, times) in collapse_repeats(st.activity.iter().map(String::as_str)) {
                                let text = if times > 1 { format!("{line}  \u{d7}{times}") } else { line.to_string() };
                                ui.add(
                                    egui::Label::new(RichText::new(text).monospace().size(12.5).color(theme::ACTIVITY))
                                        .wrap(),
                                );
                            }
                        },
                    );
                },
            );
        });
    }

    fn settings_tab(&mut self, ui: &mut Ui, st: &AppState, out: &mut Vec<Command>) {
        let l = self.lang();
        self.settings.sync_if_clean(&self.config);
        let env = SettingsEnv {
            lang: l,
            models: &self.models,
            paths: &self.paths,
            updater: self.updater.as_ref(),
            probe: self.wizard.probe(),
            autostart: self.hooks.autostart,
        };
        if let Some(cfg) = self.settings.ui(ui, &env, &self.config) {
            if let Some(u) = &self.updater {
                u.set_settings(cfg.update);
            }
            // Turning the phone on starts the setup on the Phone tab; go there so the user sees what happens next.
            if cfg.phone.enabled && !self.config.phone.enabled {
                self.tab = MainTab::Phone;
            }
            self.config = cfg.clone();
            out.push(Command::ApplyConfig(Box::new(cfg)));
        }
        if let Some(what) = self.settings.take_download() {
            self.start_download(what, &st.connection);
        }
    }

    fn main_window(&mut self, ctx: &Context, st: &AppState, out: &mut Vec<Command>) {
        let frame = egui::Frame::new().fill(theme::BG).inner_margin(egui::Margin::same(16));
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            self.header(ui, st);
            if let Some(u) = &self.updater {
                self.update_banner.ui(ui, self.config.ui_language, u, updates::call_open(st));
            }
            ui.add_space(8.0);
            if self.wizard.first_run_active() {
                let mut env = WizardEnv {
                    lang: self.config.ui_language,
                    connection: &st.connection,
                    config: &mut self.config,
                    paths: &self.paths,
                    hooks: &self.hooks,
                };
                ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.wizard.ui(ui, &mut env, out));
                return;
            }
            self.tab_bar(ui, st);
            ui.add_space(8.0);
            match self.tab {
                MainTab::Contacts => {
                    let env = ListEnv { lang: self.lang(), config: &self.config };
                    self.list.ui(ui, st, &env, out);
                }
                MainTab::Phone => self.phone_tab(ui, st, out),
                MainTab::Recordings => self.recordings.ui(ui, st, self.config.ui_language, out),
                MainTab::Settings => self.settings_tab(ui, st, out),
            }
        });
    }

    /// The import dialog: opened by the list, by Settings or by a list file dropped on the window. A save applies
    /// the new contact settings like a settings save (the core reloads the list) and shows the list.
    fn import_tick(&mut self, ctx: &Context, out: &mut Vec<Command>) {
        let l = self.lang();
        // Both requests are taken every frame, so neither is left over for later.
        let asked = self.list.take_import_request() | self.settings.take_import_request();
        if self.wizard.first_run_active() {
            return;
        }
        if asked {
            self.import.open(None);
        }
        if let Some(file) = import::dropped_file(ctx) {
            self.import.open(Some(file));
        }
        import::drop_overlay(ctx, l);
        let data_dir = self.config.data_dir(&self.paths);
        let env = ImportEnv { lang: l, config: &self.config, data_dir: &data_dir, pick: import::pick_csv };
        if let Some(contacts) = self.import.show(ctx, &env) {
            self.settings.set_contacts(&contacts);
            self.config.contacts = contacts;
            self.tab = MainTab::Contacts;
            out.push(Command::ApplyConfig(Box::new(self.config.clone())));
        }
    }

    /// One frame of everything but the window chrome (icon, tray, updates): the main window and the caller cards.
    fn frame_ui(&mut self, ctx: &Context, st: &AppState) {
        let mut out = Vec::new();
        // Downloads finish and the disk is probed even while the Phone tab is not open.
        let mut env = WizardEnv {
            lang: self.config.ui_language,
            connection: &st.connection,
            config: &mut self.config,
            paths: &self.paths,
            hooks: &self.hooks,
        };
        self.wizard.tick(ctx, &mut env, &mut out);
        if self.hooks.start_downloads && !self.downloads_started {
            self.downloads_started = true;
            self.wizard.download_missing(&env);
        }
        self.main_window(ctx, st, &mut out);
        self.import_tick(ctx, &mut out);
        // The first start's questions are done: with a phone the next thing is pairing, otherwise the list.
        if self.wizard.take_finished() {
            let connected = matches!(st.connection, Connection::Connected { .. });
            self.tab = if self.config.phone.enabled && !connected { MainTab::Phone } else { MainTab::Contacts };
        }

        let monitor = ctx.input(|i| i.viewport().monitor_size);
        #[cfg(windows)]
        let parked = self.tray.as_ref().is_some_and(tray::Tray::in_tray);
        #[cfg(not(windows))]
        let parked = false;
        if !parked && monitor.is_some() {
            self.monitor = monitor;
        }
        let env = CardEnv { lang: self.lang(), profile: &self.config.profile, monitor: self.monitor.or(monitor) };
        self.cards.show(ctx, st, &env, &mut out);

        for cmd in out {
            self.backend.send(cmd);
        }
        // Countdowns and progress bars move without any event.
        let animating = self.wizard.busy()
            || self.pairing.busy()
            || matches!(st.connection, Connection::Failed { .. })
            || !st.cards.is_empty();
        if animating {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
    }
}

impl MuhatapApp {
    /// The icon's tooltip and menu in the current language, with the phone state and an update notice.
    #[cfg(windows)]
    fn tray_texts(&self, st: &AppState) -> tray::TrayTexts {
        let l = self.lang();
        let (_, phone) = phone_pill(&st.connection, l);
        let update = self.updater.as_ref().is_some_and(|u| u.status().offer().is_some());
        tray::TrayTexts {
            tip: format!("Muhatap \u{b7} {phone}"),
            open: t(l, "tray.open").into(),
            update: update.then(|| t(l, "tray.update").into()),
            quit: t(l, "tray.quit").into(),
        }
    }

    /// Adds the tray icon once the window exists. Closing the window hides it in the tray (only the icon's "Quit" ends the
    /// app), and a start at login goes straight there.
    #[cfg(windows)]
    fn tray_tick(&mut self, ctx: &Context, frame: &eframe::Frame, st: &AppState) {
        if !self.tray_tried
            && let Some(hwnd) = winicon::hwnd(frame)
        {
            self.tray_tried = true;
            self.tray = tray::Tray::start(hwnd, self.tray_texts(st));
            if self.tray.is_none() {
                log::warn!("no tray icon; closing the window quits Muhatap");
            }
        }
        let texts = self.tray_texts(st);
        let Some(tray) = &self.tray else { return };
        tray.set_texts(texts);
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.restarting {
                log::info!("closing for the update");
            } else if tray.quitting() {
                log::info!("closing: quit from the tray icon");
            } else {
                log::info!("window closed to the tray");
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                tray.hide_main();
            }
        }
        // eframe shows the window after painting its first frame, so the start at login hides it after that.
        if self.start_minimized {
            if ctx.cumulative_pass_nr() > 0 {
                self.start_minimized = false;
                tray.hide_main();
            } else {
                ctx.request_repaint();
            }
        }
    }
}

impl MuhatapApp {
    /// A second start of the app asked for the window: restore it like a click on the tray icon.
    fn bring_to_front(&mut self, ctx: &Context) {
        self.start_minimized = false;
        #[cfg(windows)]
        if let Some(tray) = &self.tray {
            tray.show_main();
            return;
        }
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
    }

    /// Starts the update worker once, and closes the window for a restart when a new version is installed and no
    /// call is open, behind a closed card included (`main` then starts the new exe).
    fn update_tick(&mut self, ctx: &Context, st: &AppState) {
        let updater = self.updater.get_or_insert_with(|| {
            let ctx = ctx.clone();
            Updater::start(&self.paths, self.config.update, Arc::new(move || ctx.request_repaint()))
        });
        let installed = matches!(updater.status().install, InstallState::Installed(_));
        if !self.restarting && installed && !updates::call_open(st) {
            self.restarting = true;
            crate::update::schedule_relaunch();
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }
}

impl eframe::App for MuhatapApp {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        // Retried for a few frames in case the window handle is not there yet.
        #[cfg(windows)]
        if self.resource_icon_pending {
            self.resource_icon_pending = !winicon::apply(frame) && ctx.cumulative_pass_nr() < 30;
        }
        let st = self.snapshot();
        #[cfg(windows)]
        self.tray_tick(ctx, frame, &st);
        #[cfg(not(windows))]
        let _ = frame;
        // With a tray icon (or while it is still being set up) the start at login goes to the tray instead.
        #[cfg(windows)]
        let tray_takes_start = self.tray.is_some() || !self.tray_tried;
        #[cfg(not(windows))]
        let tray_takes_start = false;
        if !tray_takes_start && std::mem::take(&mut self.start_minimized) {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        if st.show_requests != self.shown_requests {
            self.shown_requests = st.show_requests;
            self.bring_to_front(ctx);
        }
        self.update_tick(ctx, &st);
        self.frame_ui(ctx, &st);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        #[cfg(windows)]
        {
            self.tray = None;
        }
        self.backend.send(Command::Shutdown);
    }
}

/// The header's phone pill: green connected, amber searching or waiting for setup, grey off, red problem.
fn phone_pill(c: &Connection, l: UiLanguage) -> (Color32, &'static str) {
    match c {
        Connection::Off => (MUTED, t(l, "conn.off")),
        Connection::NeedsAdb => (WARN, t(l, "conn.needs_setup")),
        Connection::Searching => (WARN, t(l, "conn.searching")),
        Connection::Connected { .. } => (GREEN, t(l, "conn.connected")),
        Connection::Failed { .. } => (RED, t(l, "conn.problem")),
    }
}

/// The header's transcription pill; a running setup download shows its total percent.
fn speech_pill(e: &EngineState, downloading: Option<u32>, l: UiLanguage) -> (Color32, String) {
    if let Some(percent) = downloading {
        return (WARN, t(l, "engine.downloading").replace("{n}", &percent.to_string()));
    }
    let (color, key) = match e {
        EngineState::Disabled => (MUTED, "engine.disabled"),
        EngineState::NotInstalled => (WARN, "engine.not_installed"),
        EngineState::Starting => (WARN, "engine.starting"),
        EngineState::Ready(_) => (GREEN, "engine.ready"),
        EngineState::Failed(_) => (RED, "engine.failed"),
    };
    (color, t(l, key).to_string())
}

/// What the Phone tab's status card says for a connection state.
struct PhoneStatus {
    color: Color32,
    title: &'static str,
    sentence: String,
    /// Offer "Retry now".
    retry: bool,
    /// Point at the pairing section (a phone that was never paired is never found).
    pair_hint: bool,
}

fn phone_status(c: &Connection, l: UiLanguage) -> PhoneStatus {
    let status = |color, title: &str, sentence: &str, retry, pair_hint| PhoneStatus {
        color,
        title: t(l, title),
        sentence: t(l, sentence).to_string(),
        retry,
        pair_hint,
    };
    match c {
        Connection::Connected { .. } => status(GREEN, "conn.connected", "phone.connected", false, false),
        Connection::Searching => status(WARN, "conn.searching", "phone.searching", true, true),
        Connection::NeedsAdb => status(WARN, "conn.needs_setup", "phone.needs_adb", false, false),
        Connection::Off => status(MUTED, "conn.off", "phone.starting", false, false),
        Connection::Failed { .. } => {
            let mut s = status(RED, "conn.problem", "phone.failed", true, true);
            s.sentence = connection_text(c, l).1;
            s
        }
    }
}

/// Lines in a row that say the same thing after their time ("12:00:01 Telefon: …") are shown once with a count.
fn collapse_repeats<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<(&'a str, usize)> {
    let body = |line: &'a str| line.split_once(' ').map_or(line, |(_, rest)| rest);
    let mut out: Vec<(&str, usize)> = Vec::new();
    for line in lines {
        match out.last_mut() {
            Some((last, n)) if body(last) == body(line) => {
                *last = line;
                *n += 1;
            }
            _ => out.push((line, 1)),
        }
    }
    out
}

/// Colour and text for the phone connection line.
fn connection_text(c: &Connection, l: UiLanguage) -> (egui::Color32, String) {
    match c {
        Connection::Off => (MUTED, t(l, "conn.off").into()),
        Connection::NeedsAdb => (ACCENT, t(l, "conn.needs_adb").into()),
        Connection::Searching => (MUTED, t(l, "conn.searching").into()),
        Connection::Connected { serial } => (GREEN, format!("{}  \u{b7}  {serial}", t(l, "conn.connected"))),
        Connection::Failed { reason, retry_in_sec } => {
            (RED, format!("{}  \u{b7}  {} {retry_in_sec} {}", reason.text(l), t(l, "conn.retry_in"), t(l, "unit.sec")))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;

    /// A backend that only records what the UI sends.
    struct Fake {
        state: Arc<Mutex<AppState>>,
        sent: Arc<Mutex<Vec<Command>>>,
    }

    impl Backend for Fake {
        fn state(&self) -> Arc<Mutex<AppState>> {
            self.state.clone()
        }

        fn send(&self, cmd: Command) {
            self.sent.lock().unwrap().push(cmd);
        }
    }

    fn state(connection: Connection) -> AppState {
        AppState {
            connection,
            engine: EngineState::Ready("small".into()),
            activity: VecDeque::from(["10:00:01 Telefon bağlandı: test".to_string()]),
            loading: false,
            ..AppState::new(Config::default())
        }
    }

    fn hooks() -> Hooks {
        Hooks {
            probe: |_, _| Probe {
                adb: true,
                engine: true,
                engine_variant: Some(EngineVariant::Cpu),
                models: vec!["small".into()],
            },
            models: Vec::new,
            has_nvidia_gpu: || false,
            pairing_code: || PairingCode { service_name: "muhatap-test".into(), password: "test".into() },
            spawn: |_, _| unreachable!("nothing is downloaded"),
            autostart: |_| Ok(()),
            start_tab: MainTab::Contacts,
            start_downloads: false,
        }
    }

    struct World {
        app: MuhatapApp,
        sent: Arc<Mutex<Vec<Command>>>,
        fonts: bool,
        _dir: tempfile::TempDir,
    }

    fn harness(connection: Connection, phone: bool) -> Harness<'static, World> {
        let dir = tempfile::tempdir().unwrap();
        let sent: Arc<Mutex<Vec<Command>>> = Arc::default();
        let backend = Fake { state: Arc::new(Mutex::new(state(connection))), sent: sent.clone() };
        let mut config = Config::default();
        config.phone.enabled = phone;
        config.transcription.model = "small".into();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        let app = MuhatapApp::new(Box::new(backend), config, paths, hooks(), &RunOptions::default());
        let world = World { app, sent, fonts: false, _dir: dir };
        Harness::builder().with_size(egui::vec2(900.0, 1100.0)).build_state(
            |ctx, w: &mut World| {
                if !w.fonts {
                    theme::install_fonts(ctx);
                    theme::apply(ctx);
                    w.fonts = true;
                    ctx.request_repaint();
                    return;
                }
                let st = w.app.snapshot();
                w.app.frame_ui(ctx, &st);
            },
            world,
        )
    }

    fn sent(h: &Harness<'static, World>, wanted: impl Fn(&Command) -> bool) -> bool {
        h.state().sent.lock().unwrap().iter().any(wanted)
    }

    #[test]
    fn opens_on_contacts_and_the_tabs_switch_by_label() {
        let mut h = harness(Connection::Connected { serial: "192.168.1.20:5555".into() }, true);
        h.run_steps(3);
        assert_eq!(h.state().app.tab, MainTab::Contacts, "the list is the first screen");
        assert!(h.query_by_label_contains("kişi kayıtlı").is_none(), "the header has no contact count");

        h.get_by_label("Telefon").click();
        h.run_steps(2);
        assert_eq!(h.state().app.tab, MainTab::Phone);
        h.get_by_label_contains("Telefon hazır");
        h.get_by_label("Ayrıntılar (günlük)");

        h.get_by_label("Ayarlar").click();
        h.run_steps(2);
        assert_eq!(h.state().app.tab, MainTab::Settings);
        h.get_by_label("Hakkında");

        h.get_by_label("Kişiler").click();
        h.run_steps(2);
        assert_eq!(h.state().app.tab, MainTab::Contacts);

        // A click on a header pill opens the Phone tab.
        h.get_by_label("Telefon bağlı").click();
        h.run_steps(2);
        assert_eq!(h.state().app.tab, MainTab::Phone);
        h.get_by_label("Yazıya dökme hazır");
    }

    #[test]
    fn the_phone_tab_says_what_to_do_in_each_state() {
        let cases = [
            (Connection::Searching, "Telefon aranıyor…", true),
            (Connection::NeedsAdb, "Telefon kurulumu bekliyor", false),
            (
                Connection::Failed { reason: crate::phone::PhoneError::NotFound, retry_in_sec: 20 },
                "Telefon bağlanamadı",
                true,
            ),
            (Connection::Connected { serial: "s".into() }, "Telefon bağlı", false),
        ];
        for (connection, title, retry) in cases {
            let mut h = harness(connection.clone(), true);
            h.state_mut().app.tab = MainTab::Phone;
            h.run_steps(3);
            assert_eq!(h.get_all_by_label(title).count(), 2, "{connection:?}: the pill and the card say {title}");
            assert_eq!(h.query_by_label("Şimdi dene").is_some(), retry, "{connection:?}");
            if retry {
                h.get_by_label("Şimdi dene").click();
                h.run_steps(2);
                assert!(sent(&h, |c| matches!(c, Command::Reconnect)), "{connection:?}: retry reconnects");
            }
        }
    }

    #[test]
    fn without_a_phone_the_phone_tab_offers_to_connect_one() {
        let mut h = harness(Connection::Off, false);
        h.state_mut().app.tab = MainTab::Phone;
        h.run_steps(3);
        h.get_by_label("Telefon kapalı");
        assert!(h.query_by_label("Yazıya dökme hazır").is_none(), "no transcription pill without a phone");
        h.get_by_label("Muhatap telefonsuz kullanılıyor");
        h.get_by_label("Telefonu bağla").click();
        h.run_steps(2);
        assert!(h.state().app.config.phone.enabled, "the phone is turned on at once");
        assert!(sent(&h, |c| matches!(c, Command::ApplyConfig(c) if c.phone.enabled)));
    }

    #[test]
    fn repeated_activity_lines_are_shown_once_with_a_count() {
        let searching = "Telefon: aranıyor";
        let lines = [format!("10:00:01 {searching}"), format!("10:00:21 {searching}"), format!("10:00:41 {searching}")];
        let lines: Vec<&str> = lines.iter().map(String::as_str).chain(["10:01:00 Bağlandı"]).collect();
        let shown = collapse_repeats(lines.into_iter());
        assert_eq!(shown, vec![("10:00:41 Telefon: aranıyor", 3), ("10:01:00 Bağlandı", 1)]);
    }

    /// A list file dropped on the window opens the import dialog with it; saving there applies the new contact
    /// settings (the core reloads the list), keeps them in the settings draft and shows the list.
    #[test]
    fn a_dropped_list_is_imported_and_applied() {
        let mut h = harness(Connection::Off, false);
        h.state_mut().app.tab = MainTab::Settings;
        h.run_steps(3);
        let file = h.state().app.config.data_dir(&h.state().app.paths).join("satis.csv");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "Ad Soyad;Telefon;Durum\r\nAyşe Örnek;0555 000 00 01;yeni\r\n").unwrap();
        h.input_mut().dropped_files.push(egui::DroppedFile { path: Some(file.clone()), ..Default::default() });
        h.run_steps(2);
        assert!(h.state().app.import.is_open(), "the drop opens the dialog");
        // The file is read on its own thread.
        for _ in 0..1000 {
            if !h.state().app.import.is_reading() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            h.run_steps(1);
        }
        h.run_steps(2);
        h.get_by_label("1 kişi okundu");
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        assert!(!h.state().app.import.is_open());
        assert_eq!(h.state().app.tab, MainTab::Contacts, "the list is shown after the import");
        let applied = |c: &Command| {
            matches!(c, Command::ApplyConfig(c) if c.contacts.file == "satis.csv"
                && c.contacts.phone == "Telefon" && c.contacts.name == "Ad Soyad" && c.contacts.status == "Durum")
        };
        assert!(sent(&h, applied), "the new contact settings are applied");
        assert!(!h.state().app.settings.is_dirty(), "the settings draft took the new list over");
    }

    /// Settings > Kişi listesi shows the list in use and opens the import dialog.
    #[test]
    fn settings_open_the_import_dialog() {
        let mut h = harness(Connection::Off, false);
        h.state_mut().app.tab = MainTab::Settings;
        h.run_steps(3);
        h.get_by_label("Kişi listesi");
        h.get_by_label_contains("Numara: phone");
        h.get_by_label("Listeyi içe aktar…").click();
        h.run_steps(2);
        assert!(h.state().app.import.is_open());
        h.get_by_label("Dosya seç…");
        h.get_by_label("İptal").click();
        h.run_steps(2);
        assert!(!h.state().app.import.is_open());
    }

    #[test]
    fn a_language_switch_takes_an_untouched_preset_along() {
        let mut config = Config::default();
        set_language(&mut config, UiLanguage::En);
        assert_eq!(Some(config.profile.clone()), Profile::preset("general", UiLanguage::En));
        // An edited profile stays as the user wrote it.
        config.profile.interests.push("Özel".into());
        let edited = config.profile.clone();
        set_language(&mut config, UiLanguage::Tr);
        assert_eq!(config.profile, edited);
        assert_eq!(config.ui_language, UiLanguage::Tr);
        assert_eq!(config.transcription.language, "tr", "a switch in Settings leaves the speech language alone");
    }

    #[test]
    fn a_first_start_in_english_does_not_transcribe_as_turkish() {
        let mut config = Config::default();
        set_first_language(&mut config, UiLanguage::En);
        assert_eq!((config.transcription.language.as_str(), config.transcription.prompt.as_str()), ("auto", ""));
        set_first_language(&mut config, UiLanguage::Tr);
        assert_eq!(config.transcription.language, "tr");
        assert_eq!(config.transcription.prompt, crate::config::TURKISH_PROMPT);
        // A language the user set stays.
        config.transcription.language = "en".into();
        set_first_language(&mut config, UiLanguage::Tr);
        assert_eq!(config.transcription.language, "en");
    }
}
