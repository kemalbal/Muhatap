//! Setup wizard. OWNER: ui agent.
//!
//! On a first start (no config file yet) it asks one thing at a time, so a new user always knows the next step: the
//! interface language, the line of work (profile preset), whether a phone is used, then the downloads the phone needs
//! (phone tools, speech engine, speech model) behind one button with a total progress bar, and last "start Muhatap
//! when I sign in". Later starts only show missing downloads, in the Phone tab. Phone pairing lives in
//! [`super::pairing`].
//!
//! Every download is one [`Task`] started through [`Hooks::spawn`]. When a task finishes the wizard asks the core to
//! reconnect (adb) or restart the engine (engine, model).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use eframe::egui::{ProgressBar, RichText, Ui};

use super::i18n::{model_note, t};
use super::theme::{self, ACCENT, GREEN, MUTED, RED};
use super::{Hooks, JobFn};
use crate::config::{Config, EngineChoice, PRESETS, Profile, UiLanguage};
use crate::core::{Command, Connection};
use crate::paths::Paths;
use crate::setup::catalog::{self, EngineVariant, ModelInfo};
use crate::setup::download::{DownloadState, Task};
use crate::setup::install;

/// How often installed components are looked up on disk.
const PROBE_EVERY: Duration = Duration::from_millis(1500);
/// Download sizes in MB for the "Download (≈ X GB)" button; the real sizes are only known once a download starts.
const ADB_MB: u64 = 12;
const ENGINE_CPU_MB: u64 = 20;
const ENGINE_CUDA_MB: u64 = 740;

/// The interface language for a first start: Turkish when Windows' display language is Turkish, English otherwise,
/// so nobody starts in an interface they cannot read.
pub fn default_ui_language() -> UiLanguage {
    language_for_langid(windows_ui_langid())
}

#[cfg(windows)]
fn windows_ui_langid() -> Option<u16> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // SAFETY: takes no arguments and only reads the user's setting.
    Some(unsafe { GetUserDefaultUILanguage() })
}

#[cfg(not(windows))]
fn windows_ui_langid() -> Option<u16> {
    None
}

/// A LANGID's low ten bits are the primary language; Turkish is 0x1f.
fn language_for_langid(langid: Option<u16>) -> UiLanguage {
    match langid {
        Some(id) if id & 0x03ff == 0x001f => UiLanguage::Tr,
        _ => UiLanguage::En,
    }
}

/// What is installed right now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    pub adb: bool,
    pub engine: bool,
    /// Which engine build is installed (`None` when there is none).
    pub engine_variant: Option<EngineVariant>,
    /// Ids of installed models.
    pub models: Vec<String>,
}

impl Probe {
    /// Looks at the disk through the `setup::install` functions.
    pub fn detect(paths: &Paths, _config: &Config) -> Probe {
        let engine = install::engine_installed(paths).map(|(_, variant)| variant);
        Probe {
            adb: install::adb_installed(paths).is_some(),
            engine: engine.is_some(),
            engine_variant: engine,
            models: catalog::models()
                .into_iter()
                .filter(|m| install::model_installed(paths, m))
                .map(|m| m.id.to_string())
                .collect(),
        }
    }
}

/// A download asked for from somewhere else (Settings, the Phone tab's "install the processor version").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Download {
    Engine(EngineVariant),
    Model(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Adb,
    Engine,
    Model,
}

/// A running or finished download job, with what it was for.
struct Job {
    task: Arc<Task>,
    variant: EngineVariant,
    model: String,
}

/// What the user did with a job's controls.
enum JobEvent {
    None,
    Cancel,
    Retry,
}

/// Everything the wizard needs from the app for one frame.
pub struct WizardEnv<'a> {
    pub lang: UiLanguage,
    pub connection: &'a Connection,
    pub config: &'a mut Config,
    pub paths: &'a Paths,
    pub hooks: &'a Hooks,
}

/// State of the setup wizard.
pub struct Wizard {
    probe: Probe,
    probed_at: Option<Instant>,
    models: Vec<ModelInfo>,
    gpu: Arc<Mutex<Option<bool>>>,
    gpu_started: bool,
    adb_job: Option<Job>,
    engine_job: Option<Job>,
    model_job: Option<Job>,
    engine_pick: Option<EngineVariant>,
    model_pick: Option<String>,
    /// Downloads counted in the total progress bar, with their estimated size in MB.
    targets: Vec<(Step, u64)>,
    /// Targets that finished; they count as full in the total.
    completed: Vec<Step>,
    // ---- first start, one question at a time
    ask_language: bool,
    /// Which line of work the buttons and statuses are for.
    ask_profile: bool,
    ask_phone: bool,
    /// The last question ("start at sign-in") is still open.
    finish_pending: bool,
    /// The user chose to finish before the downloads were done; they go on in the Phone tab.
    downloads_skipped: bool,
    autostart: bool,
    autostart_failed: bool,
    /// The first start's questions were just completed; read once by the app to pick the tab.
    just_finished: bool,
    /// A download finished during the first start: the last step restarts the speech engine with the new settings.
    held_restart: bool,
}

impl Wizard {
    pub fn new(hooks: &Hooks, first_run: bool) -> Self {
        Self {
            probe: Probe::default(),
            probed_at: None,
            models: (hooks.models)(),
            gpu: Arc::new(Mutex::new(None)),
            gpu_started: false,
            adb_job: None,
            engine_job: None,
            model_job: None,
            engine_pick: None,
            model_pick: None,
            targets: Vec::new(),
            completed: Vec::new(),
            ask_language: first_run,
            ask_profile: first_run,
            ask_phone: first_run,
            finish_pending: first_run,
            downloads_skipped: false,
            autostart: true,
            autostart_failed: false,
            just_finished: false,
            held_restart: false,
        }
    }

    fn gpu(&self) -> Option<bool> {
        self.gpu.lock().ok().and_then(|g| *g)
    }

    /// What was found on disk at the last look.
    pub fn probe(&self) -> &Probe {
        &self.probe
    }

    fn adb_done(&self, connection: &Connection) -> bool {
        self.probe.adb || *connection != Connection::NeedsAdb
    }

    /// During the first start the model that counts is the one the wizard offers (see [`Wizard::model_choice`]); the
    /// last step writes it into the settings.
    fn model_done(&self, config: &Config) -> bool {
        let id = if self.first_run_active() { self.model_choice(config) } else { config.transcription.model.clone() };
        self.probe.models.contains(&id)
    }

    /// Components the current settings need and the disk does not have.
    fn missing(&self, config: &Config, connection: &Connection) -> Vec<Step> {
        let mut steps = Vec::new();
        if config.phone.enabled && !self.adb_done(connection) {
            steps.push(Step::Adb);
        }
        if config.transcribes() && !self.probe.engine {
            steps.push(Step::Engine);
        }
        if config.transcribes() && !self.model_done(config) {
            steps.push(Step::Model);
        }
        steps
    }

    /// True when the wizard has something to show: a first-start question, a missing component or a download. Without
    /// a phone no component is needed.
    pub fn needed(&self, config: &Config, connection: &Connection) -> bool {
        let phone = config.phone.enabled && (self.probed_at.is_none() || !self.missing(config, connection).is_empty());
        self.first_run_active() || phone || self.has_jobs()
    }

    /// True while the first start's questions own the main window (instead of the tabs).
    pub fn first_run_active(&self) -> bool {
        self.ask_language || self.ask_profile || self.ask_phone || self.finish_pending
    }

    /// Sends changed settings to the core, which saves them to config.toml at once. During the first start they stay
    /// in the app's config until the last step sends them all with `setup_done`, so a setup quit half-way (or a restart
    /// during the long downloads) asks its questions again and keeps none of its answers half-applied.
    fn apply(&mut self, config: &Config, restart: bool, out: &mut Vec<Command>) {
        if self.first_run_active() {
            self.held_restart |= restart;
            return;
        }
        out.push(Command::ApplyConfig(Box::new(config.clone())));
        if restart {
            out.push(Command::RestartEngine);
        }
    }

    /// True once, right after the first start's questions were completed.
    pub fn take_finished(&mut self) -> bool {
        std::mem::take(&mut self.just_finished)
    }

    /// True while downloads run (the app keeps repainting).
    pub fn busy(&self) -> bool {
        self.jobs().any(|job| {
            matches!(
                job.task.progress.state(),
                DownloadState::Queued
                    | DownloadState::Downloading
                    | DownloadState::Verifying
                    | DownloadState::Extracting
            )
        })
    }

    fn jobs(&self) -> impl Iterator<Item = &Job> {
        [&self.adb_job, &self.engine_job, &self.model_job].into_iter().flatten()
    }

    fn has_jobs(&self) -> bool {
        self.jobs().next().is_some()
    }

    /// The total download progress in percent while a download runs (the header's transcription pill).
    pub fn progress_percent(&self) -> Option<u32> {
        if !self.busy() {
            return None;
        }
        Some((self.total_fraction().unwrap_or(0.0) * 100.0).round() as u32)
    }

    /// Periodic work: refresh the probe, detect the GPU once, finish completed jobs. Runs every frame, also while the
    /// wizard is not on screen, so a download that ends in the background is taken over at once.
    pub fn tick(&mut self, ctx: &egui::Context, env: &mut WizardEnv, out: &mut Vec<Command>) {
        if !self.gpu_started {
            self.gpu_started = true;
            let (slot, detect, ctx) = (self.gpu.clone(), env.hooks.has_nvidia_gpu, ctx.clone());
            std::thread::spawn(move || {
                let found = detect();
                if let Ok(mut s) = slot.lock() {
                    *s = Some(found);
                }
                ctx.request_repaint();
            });
        }
        for step in [Step::Adb, Step::Engine, Step::Model] {
            self.finish_if_done(step, env, out);
        }
        if !self.has_jobs() {
            self.targets.clear();
            self.completed.clear();
        }
        if self.probed_at.is_none_or(|t| t.elapsed() > PROBE_EVERY) {
            self.probe = (env.hooks.probe)(env.paths, env.config);
            self.probed_at = Some(Instant::now());
        }
    }

    fn job(&self, step: Step) -> Option<&Job> {
        match step {
            Step::Adb => self.adb_job.as_ref(),
            Step::Engine => self.engine_job.as_ref(),
            Step::Model => self.model_job.as_ref(),
        }
    }

    fn job_mut(&mut self, step: Step) -> &mut Option<Job> {
        match step {
            Step::Adb => &mut self.adb_job,
            Step::Engine => &mut self.engine_job,
            Step::Model => &mut self.model_job,
        }
    }

    /// A job that ended in `Done` hands over to the core and is dropped.
    fn finish_if_done(&mut self, step: Step, env: &mut WizardEnv, out: &mut Vec<Command>) {
        let Some(job) = self.job(step) else { return };
        if job.task.progress.state() != DownloadState::Done {
            return;
        }
        let (variant, model) = (job.variant, job.model.clone());
        *self.job_mut(step) = None;
        if !self.completed.contains(&step) {
            self.completed.push(step);
        }
        self.probed_at = None;
        match step {
            Step::Adb => out.push(Command::Reconnect),
            Step::Engine => {
                env.config.transcription.engine = match variant {
                    EngineVariant::Cuda12 => EngineChoice::Cuda,
                    EngineVariant::Cpu => EngineChoice::Cpu,
                };
                self.apply(env.config, true, out);
            }
            Step::Model => {
                env.config.transcription.model = model;
                self.apply(env.config, true, out);
            }
        }
    }

    // -----------------------------------------------------------------------------------------------------------------
    // Choices

    fn engine_variant(&self, config: &Config) -> EngineVariant {
        self.engine_pick.unwrap_or(match config.transcription.engine {
            EngineChoice::Cuda => EngineVariant::Cuda12,
            EngineChoice::Cpu => EngineVariant::Cpu,
            EngineChoice::Auto if self.gpu() == Some(true) => EngineVariant::Cuda12,
            EngineChoice::Auto => EngineVariant::Cpu,
        })
    }

    /// large-v3-turbo on a GPU, small on a CPU.
    fn recommended_model(&self) -> Option<&ModelInfo> {
        let pick = if self.gpu() == Some(true) {
            self.models.iter().find(|m| m.id.contains("turbo"))
        } else {
            self.models
                .iter()
                .find(|m| m.id.starts_with("small"))
                .or_else(|| self.models.iter().find(|m| m.cpu_friendly))
        };
        pick.or(self.models.first())
    }

    /// The user's pick, else the configured model, else the recommended one. During the first start the configured
    /// model is only the default (large-v3-turbo, too slow on a CPU), so it counts only when it is already installed.
    fn model_choice(&self, config: &Config) -> String {
        let configured = &config.transcription.model;
        let keep = !self.first_run_active() || self.probe.models.contains(configured);
        self.model_pick
            .clone()
            .or_else(|| self.models.iter().find(|m| keep && m.id == *configured).map(|m| m.id.to_string()))
            .or_else(|| self.recommended_model().map(|m| m.id.to_string()))
            .unwrap_or_default()
    }

    /// Estimated download size of a step in MB, for the current choices.
    fn estimated_mb(&self, step: Step, config: &Config) -> u64 {
        match step {
            Step::Adb => ADB_MB,
            Step::Engine => match self.engine_variant(config) {
                EngineVariant::Cuda12 => ENGINE_CUDA_MB,
                EngineVariant::Cpu => ENGINE_CPU_MB,
            },
            Step::Model => {
                let id = self.model_choice(config);
                self.models.iter().find(|m| m.id == id).map_or(0, |m| u64::from(m.size_mb))
            }
        }
    }

    /// The share of the counted downloads that is done, weighted by size; `None` when nothing is counted.
    fn total_fraction(&self) -> Option<f32> {
        let total: u64 = self.targets.iter().map(|(_, mb)| (*mb).max(1)).sum();
        if total == 0 {
            return None;
        }
        let done: f64 = self
            .targets
            .iter()
            .map(|(step, mb)| {
                let share = if self.completed.contains(step) {
                    1.0
                } else {
                    self.job(*step).and_then(|j| j.task.progress.fraction()).map_or(0.0, f64::from)
                };
                share * (*mb).max(1) as f64
            })
            .sum();
        Some((done / total as f64).clamp(0.0, 1.0) as f32)
    }

    // -----------------------------------------------------------------------------------------------------------------
    // Jobs

    fn start(&mut self, step: Step, env: &WizardEnv) {
        if self.job(step).is_some() {
            return;
        }
        let paths = env.paths.clone();
        let variant = self.engine_variant(env.config);
        let model_id = self.model_choice(env.config);
        let (label, job): (&str, JobFn) = match step {
            Step::Adb => ("adb", Box::new(move |p, c| install::install_platform_tools(&paths, p, c).map(|_| ()))),
            Step::Engine => (
                "engine",
                Box::new(move |p, c| {
                    let asset = catalog::latest_engine_asset(variant)?;
                    install::install_engine(&paths, &asset, p, c).map(|_| ())
                }),
            ),
            Step::Model => {
                let Some(info) = self.models.iter().find(|m| m.id == model_id).cloned() else { return };
                ("model", Box::new(move |p, c| install::install_model(&paths, &info, p, c).map(|_| ())))
            }
        };
        let mb = self.estimated_mb(step, env.config);
        self.completed.retain(|s| *s != step);
        match self.targets.iter_mut().find(|(s, _)| *s == step) {
            Some(target) => target.1 = mb,
            None => self.targets.push((step, mb)),
        }
        let task = (env.hooks.spawn)(label.to_string(), job);
        *self.job_mut(step) = Some(Job { task, variant, model: model_id });
    }

    /// Starts every missing download at once (the one "Download" button).
    pub fn download_missing(&mut self, env: &WizardEnv) {
        for step in self.missing(env.config, env.connection) {
            self.start(step, env);
        }
    }

    /// Starts one download asked for elsewhere, with that choice.
    pub fn download(&mut self, what: Download, env: &WizardEnv) {
        match what {
            Download::Engine(variant) => {
                if self.engine_job.is_none() {
                    self.engine_pick = Some(variant);
                    self.start(Step::Engine, env);
                }
            }
            Download::Model(id) => {
                if self.model_job.is_none() && self.models.iter().any(|m| m.id == id) {
                    self.model_pick = Some(id);
                    self.start(Step::Model, env);
                }
            }
        }
    }

    /// Draws the progress of a job; returns what the user clicked.
    fn job_ui(ui: &mut Ui, job: &Job, l: UiLanguage) -> JobEvent {
        let p = &job.task.progress;
        let (done, total, speed) =
            (p.done.load(Ordering::Relaxed), p.total.load(Ordering::Relaxed), p.speed.load(Ordering::Relaxed));
        let mut event = JobEvent::None;
        match p.state() {
            DownloadState::Failed(msg) => {
                ui.label(RichText::new(t(l, failure_key(&msg))).color(RED));
                if theme::primary_button(ui, t(l, "common.retry")).clicked() {
                    event = JobEvent::Retry;
                }
                egui::CollapsingHeader::new(theme::hint(t(l, "wiz.show_details")))
                    .id_salt(("download-error", job.task.label.as_str()))
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(msg).monospace().size(12.0).color(MUTED)).wrap());
                    });
            }
            DownloadState::Cancelled => {
                ui.label(theme::muted(t(l, "wiz.cancelled")));
                if theme::button(ui, t(l, "common.retry")).clicked() {
                    event = JobEvent::Retry;
                }
            }
            state => {
                let (text, indeterminate) = match state {
                    DownloadState::Verifying => (t(l, "wiz.verifying").to_string(), true),
                    DownloadState::Extracting => (t(l, "wiz.extracting").to_string(), true),
                    DownloadState::Queued => (t(l, "wiz.preparing").to_string(), true),
                    _ => (progress_text(done, total, speed), total == 0),
                };
                let fraction =
                    if total > 0 && !indeterminate { (done as f32 / total as f32).clamp(0.0, 1.0) } else { 1.0 };
                let bar = ProgressBar::new(fraction)
                    .text(RichText::new(text).color(theme::TEXT))
                    .fill(theme::PROGRESS)
                    .desired_width(ui.available_width().min(560.0))
                    .desired_height(22.0)
                    .animate(indeterminate);
                // The bar paints its track with `extreme_bg_color`, which equals the panel colour: darken it locally.
                ui.scope(|ui| {
                    ui.visuals_mut().extreme_bg_color = theme::BG;
                    ui.add(bar);
                });
                if matches!(state, DownloadState::Queued | DownloadState::Downloading)
                    && theme::button(ui, t(l, "common.cancel")).clicked()
                {
                    event = JobEvent::Cancel;
                }
            }
        }
        event
    }

    fn handle_event(&mut self, step: Step, event: JobEvent, env: &WizardEnv) {
        match event {
            JobEvent::None => {}
            JobEvent::Cancel => {
                if let Some(j) = self.job_mut(step) {
                    j.task.cancel.store(true, Ordering::Relaxed);
                }
            }
            JobEvent::Retry => {
                *self.job_mut(step) = None;
                self.start(step, env);
            }
        }
    }

    // -----------------------------------------------------------------------------------------------------------------
    // Drawing

    pub fn ui(&mut self, ui: &mut Ui, env: &mut WizardEnv, out: &mut Vec<Command>) {
        self.tick(&ui.ctx().clone(), env, out);
        let l = env.lang;
        if self.first_run_active() {
            ui.label(theme::section(t(l, "wiz.title")));
        }
        if self.ask_language {
            self.step_language(ui, env, out);
        } else if self.ask_profile {
            self.step_profile(ui, env, out);
        } else if self.ask_phone {
            self.step_phone(ui, env, out);
        } else {
            let missing = self.missing(env.config, env.connection);
            let downloads = !missing.is_empty() || self.has_jobs();
            if downloads && !(self.finish_pending && self.downloads_skipped) {
                let number = self.finish_pending.then_some(4);
                self.step_downloads(ui, env, number);
            }
            if self.finish_pending && (!downloads || self.downloads_skipped) {
                let number = if env.config.phone.enabled { 5 } else { 4 };
                self.step_finish(ui, env, out, number);
            }
        }
    }

    /// Step 1: the interface language, used at once (the whole window switches) and saved by the last step.
    fn step_language(&mut self, ui: &mut Ui, env: &mut WizardEnv, out: &mut Vec<Command>) {
        let l = env.lang;
        let mut picked = None;
        let mut next = false;
        Self::step_frame(ui, 1, false, t(l, "wiz.language.title"), l, |ui| {
            ui.label(theme::muted(t(l, "wiz.language.desc")));
            ui.horizontal(|ui| {
                for (lang, label) in [(UiLanguage::Tr, "Türkçe"), (UiLanguage::En, "English")] {
                    if theme::chip(ui, label, env.config.ui_language == lang).clicked() {
                        picked = Some(lang);
                    }
                }
            });
            ui.add_space(8.0);
            next = theme::primary_button(ui, t(l, "wiz.continue")).clicked();
        });
        if let Some(lang) = picked.filter(|lang| *lang != env.config.ui_language) {
            super::set_first_language(env.config, lang);
            self.apply(env.config, false, out);
        }
        if next {
            self.ask_language = false;
        }
    }

    /// Step 2: the line of work, one button per preset; "later" keeps the neutral default. Saved by the last step.
    fn step_profile(&mut self, ui: &mut Ui, env: &mut WizardEnv, out: &mut Vec<Command>) {
        let l = env.lang;
        let mut picked: Option<Profile> = None;
        let mut later = false;
        Self::step_frame(ui, 2, false, t(l, "wiz.profile.title"), l, |ui| {
            ui.label(theme::muted(t(l, "wiz.profile.desc")));
            for (id, tr, en) in PRESETS {
                ui.horizontal_wrapped(|ui| {
                    if theme::button(ui, if l == UiLanguage::Tr { tr } else { en }).clicked() {
                        picked = Profile::preset(id, l);
                    }
                    ui.label(theme::hint(t(l, &format!("preset.{id}"))));
                });
            }
            later = ui.link(t(l, "wiz.profile.later")).clicked();
        });
        if let Some(p) = picked {
            env.config.profile = p;
            self.apply(env.config, false, out);
            self.ask_profile = false;
        } else if later {
            self.ask_profile = false;
        }
    }

    /// Step 3: with or without a phone, each with one sentence on what it means.
    fn step_phone(&mut self, ui: &mut Ui, env: &mut WizardEnv, out: &mut Vec<Command>) {
        let l = env.lang;
        let mut picked = None;
        Self::step_frame(ui, 3, false, t(l, "wiz.phone.title"), l, |ui| {
            for (with, button, desc) in [
                (true, "wiz.phone.with", "wiz.phone.with_desc"),
                (false, "wiz.phone.without", "wiz.phone.without_desc"),
            ] {
                ui.horizontal_wrapped(|ui| {
                    let clicked = if with {
                        theme::primary_button(ui, t(l, button)).clicked()
                    } else {
                        theme::button(ui, t(l, button)).clicked()
                    };
                    if clicked {
                        picked = Some(with);
                    }
                    ui.label(theme::hint(t(l, desc)));
                });
            }
        });
        if let Some(enabled) = picked {
            env.config.phone.enabled = enabled;
            self.apply(env.config, false, out);
            self.ask_phone = false;
        }
    }

    /// The downloads: one line per component, one "Download (≈ X GB)" button, a total bar while they run.
    fn step_downloads(&mut self, ui: &mut Ui, env: &WizardEnv, number: Option<usize>) {
        let l = env.lang;
        let missing = self.missing(env.config, env.connection);
        let mut steps: Vec<Step> = [Step::Adb, Step::Engine, Step::Model]
            .into_iter()
            .filter(|s| missing.contains(s) || self.job(*s).is_some() || self.completed.contains(s))
            .collect();
        steps.dedup();
        let mut events = Vec::new();
        let (mut start_all, mut skip) = (false, false);
        let running = self.has_jobs();
        let mut body = |ui: &mut Ui| {
            ui.label(theme::muted(t(l, "wiz.intro")));
            ui.add_space(4.0);
            for step in &steps {
                events.push((*step, self.item_ui(ui, *step, env)));
            }
            if running && let Some(fraction) = self.total_fraction() {
                ui.add_space(4.0);
                ui.label(theme::bold(t(l, "wiz.total")));
                ui.scope(|ui| {
                    ui.visuals_mut().extreme_bg_color = theme::BG;
                    ui.add(
                        ProgressBar::new(fraction)
                            .text(RichText::new(format!("{:.0}%", fraction * 100.0)).color(theme::TEXT))
                            .fill(theme::PROGRESS)
                            .desired_width(ui.available_width().min(560.0))
                            .desired_height(22.0),
                    );
                });
            }
            let not_started: Vec<Step> = missing.iter().copied().filter(|s| self.job(*s).is_none()).collect();
            if !not_started.is_empty() {
                ui.add_space(4.0);
                if !running {
                    self.options_ui(ui, env, &not_started);
                }
                let mb: u64 = not_started.iter().map(|s| self.estimated_mb(*s, env.config)).sum();
                let label = t(l, "wiz.install_all").replace("{size}", &size_text(mb));
                start_all = theme::primary_button(ui, &label).clicked();
            }
            if self.finish_pending {
                skip = ui.link(t(l, "wiz.skip")).clicked();
            }
        };
        match number {
            Some(n) => Self::step_frame(ui, n, false, t(l, "wiz.downloads.title"), l, body),
            None => theme::panel(ui, |ui| {
                ui.label(theme::section(t(l, "wiz.downloads.title")));
                body(ui);
            }),
        }
        for (step, event) in events {
            self.handle_event(step, event, env);
        }
        if start_all {
            self.download_missing(env);
        }
        if skip {
            self.downloads_skipped = true;
        }
    }

    /// One component: name, size and state; the progress bar or the failure while it has a job.
    fn item_ui(&self, ui: &mut Ui, step: Step, env: &WizardEnv) -> JobEvent {
        let l = env.lang;
        let name = match step {
            Step::Adb => t(l, "wiz.adb.title").to_string(),
            Step::Engine => {
                let key = match self.job(step).map_or(self.engine_variant(env.config), |j| j.variant) {
                    EngineVariant::Cuda12 => "engine.cuda",
                    EngineVariant::Cpu => "engine.cpu",
                };
                format!("{}  \u{b7}  {}", t(l, "wiz.engine.title"), t(l, key))
            }
            Step::Model => {
                let id = self.job(step).map_or_else(|| self.model_choice(env.config), |j| j.model.clone());
                format!("{}  \u{b7}  {id}", t(l, "wiz.model.title"))
            }
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(theme::bold(name));
            ui.label(theme::hint(format!("\u{2248} {}", size_text(self.estimated_mb(step, env.config)))));
            if self.completed.contains(&step) {
                ui.label(RichText::new(t(l, "wiz.done")).color(GREEN));
            }
        });
        match self.job(step) {
            Some(job) => Self::job_ui(ui, job, l),
            None => JobEvent::None,
        }
    }

    /// Folded choices before the download: engine build and speech model (the recommended ones are preselected).
    fn options_ui(&mut self, ui: &mut Ui, env: &WizardEnv, steps: &[Step]) {
        let l = env.lang;
        if !steps.iter().any(|s| matches!(s, Step::Engine | Step::Model)) {
            return;
        }
        let gpu = self.gpu();
        let mut variant = self.engine_variant(env.config);
        let mut pick = self.model_choice(env.config);
        let recommended = self.recommended_model().map(|m| m.id);
        egui::CollapsingHeader::new(theme::hint(t(l, "wiz.options"))).id_salt("wizard-options").show(ui, |ui| {
            if steps.contains(&Step::Engine) {
                ui.label(theme::bold(t(l, "wiz.engine.title")));
                ui.label(theme::hint(t(l, "wiz.engine.desc")));
                let detected = match gpu {
                    None => t(l, "wiz.gpu.searching"),
                    Some(true) => t(l, "wiz.gpu.found"),
                    Some(false) => t(l, "wiz.gpu.none"),
                };
                ui.label(RichText::new(detected).color(if gpu == Some(true) { GREEN } else { MUTED }).size(13.0));
                ui.horizontal_wrapped(|ui| {
                    for (v, key) in [(EngineVariant::Cuda12, "wiz.engine.cuda"), (EngineVariant::Cpu, "wiz.engine.cpu")]
                    {
                        if theme::chip(ui, t(l, key), variant == v).clicked() {
                            variant = v;
                        }
                    }
                });
                ui.add_space(4.0);
            }
            if steps.contains(&Step::Model) {
                ui.label(theme::bold(t(l, "wiz.model.title")));
                ui.label(theme::hint(t(l, "wiz.model.desc")));
                for m in &self.models {
                    ui.horizontal_wrapped(|ui| {
                        if theme::chip(ui, &format!("{}  \u{b7}  {} MB", m.id, m.size_mb), pick == m.id).clicked() {
                            pick = m.id.to_string();
                        }
                        if Some(m.id) == recommended {
                            ui.label(RichText::new(t(l, "wiz.recommended")).color(ACCENT).size(13.0));
                        }
                        if self.probe.models.iter().any(|i| i == m.id) {
                            ui.label(RichText::new(t(l, "wiz.installed")).color(GREEN).size(13.0));
                        }
                    });
                    ui.label(theme::hint(model_note(l, m)));
                }
            }
        });
        if variant != self.engine_variant(env.config) {
            self.engine_pick = Some(variant);
        }
        if pick != self.model_choice(env.config) {
            self.model_pick = Some(pick);
        }
    }

    /// The first start's last step: start at sign-in (ticked by default), written only when kept ticked. It sends the
    /// first start's settings to the core with `setup_done`, the only thing that ends the first start: the core may
    /// have written config.toml already (a phone that connected during the setup is remembered).
    fn step_finish(&mut self, ui: &mut Ui, env: &mut WizardEnv, out: &mut Vec<Command>, number: usize) {
        let l = env.lang;
        let mut finish = false;
        let pending = self.downloads_skipped && self.has_jobs()
            || !self.missing(env.config, env.connection).is_empty() && env.config.phone.enabled;
        Self::step_frame(ui, number, false, t(l, "wiz.finish.title"), l, |ui| {
            ui.label(theme::muted(t(l, "wiz.finish.desc")));
            if pending {
                ui.label(theme::hint(t(l, "wiz.finish.later_downloads")));
            }
            ui.checkbox(&mut self.autostart, t(l, "wiz.finish.autostart"));
            ui.add_space(4.0);
            finish = theme::primary_button(ui, t(l, "wiz.finish.button")).clicked();
            if self.autostart_failed {
                ui.label(RichText::new(t(l, "wiz.finish.autostart_failed")).color(RED));
            }
        });
        if !finish {
            return;
        }
        self.autostart_failed = false;
        if let Err(e) = (env.hooks.autostart)(self.autostart) {
            log::warn!("setting start at sign-in during setup: {e:#}");
            self.autostart_failed = true;
            return;
        }
        env.config.autostart = self.autostart;
        env.config.setup_done = true;
        // The offered model becomes the setting, also when its download was skipped or is still running.
        let model = self.model_choice(env.config);
        if !model.is_empty() {
            env.config.transcription.model = model;
        }
        out.push(Command::ApplyConfig(Box::new(env.config.clone())));
        if std::mem::take(&mut self.held_restart) {
            out.push(Command::RestartEngine);
        }
        self.finish_pending = false;
        self.just_finished = true;
    }

    /// One step frame: number badge, title and body.
    fn step_frame(ui: &mut Ui, n: usize, done: bool, title: &str, l: UiLanguage, body: impl FnOnce(&mut Ui)) {
        theme::panel(ui, |ui| {
            ui.horizontal_top(|ui| {
                theme::step_badge(ui, n, done);
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(theme::bold(title).size(15.5));
                        if done {
                            ui.label(RichText::new(t(l, "wiz.done")).color(GREEN));
                        }
                    });
                    body(ui);
                });
            });
        });
    }
}

/// "1.3 GB" or "740 MB".
fn size_text(mb: u64) -> String {
    if mb >= 1000 { format!("{:.1} GB", mb as f64 / 1000.0) } else { format!("{mb} MB") }
}

/// The plain sentence for a failed download; the technical text stays behind "Show details" and in the log.
fn failure_key(detail: &str) -> &'static str {
    let d = detail.to_ascii_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| d.contains(w));
    let refused = any(&["http 403", "status: 403", "http 429", "status: 429"]);
    // Only GitHub's answers are a request limit; the model (Hugging Face) and adb (Google) come from other servers,
    // where a refusal is usually something on the user's network.
    if any(&["rate limit", "request limit"]) || refused && d.contains("github") {
        "wiz.err_rate"
    } else if refused {
        "wiz.err_refused"
    } else if any(&["os error 112", "not enough space", "no space left", "disk full"]) {
        "wiz.err_disk"
    } else if any(&["sha-256 mismatch", "checksum"]) {
        "wiz.err_checksum"
    } else if any(&["os error 32", "still using it", "being used by another process"]) {
        "wiz.err_busy"
    } else if any(&[
        "connecting to",
        "connection",
        "reading from",
        "dns",
        "resolve",
        "timed out",
        "timeout",
        "releases",
    ]) {
        "wiz.err_network"
    } else {
        "wiz.failed"
    }
}

/// "45%  -  310.2 / 740.0 MB  -  8.2 MB/s".
fn progress_text(done: u64, total: u64, speed: u64) -> String {
    let mb = |b: u64| b as f64 / 1_048_576.0;
    let mut s = if total > 0 {
        format!("{:.0}%  \u{b7}  {:.1} / {:.1} MB", done as f64 * 100.0 / total as f64, mb(done), mb(total))
    } else {
        format!("{:.1} MB", mb(done))
    };
    if speed > 0 {
        s.push_str(&format!("  \u{b7}  {:.1} MB/s", mb(speed)));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first start's questions, answered with clicks.
    mod clicks {
        use std::sync::atomic::AtomicBool;

        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;

        use super::*;
        use crate::phone::discovery::PairingCode;
        use crate::setup::download::Progress;
        use crate::ui::MainTab;

        struct World {
            wizard: Wizard,
            config: Config,
            connection: Connection,
            paths: Paths,
            hooks: Hooks,
            out: Vec<Command>,
            fonts: bool,
        }

        fn models() -> Vec<ModelInfo> {
            vec![ModelInfo {
                id: "small",
                file: "ggml-small.bin",
                size_mb: 181,
                bytes: 1,
                sha256: "",
                note: "Good balance",
                cpu_friendly: true,
            }]
        }

        /// A download that stays at its first state until the test changes it.
        fn idle_task(label: String, _job: JobFn) -> Arc<Task> {
            Arc::new(Task { label, progress: Arc::new(Progress::default()), cancel: Arc::new(AtomicBool::new(false)) })
        }

        fn hooks() -> Hooks {
            Hooks {
                probe: |_, _| Probe::default(),
                models,
                has_nvidia_gpu: || false,
                pairing_code: || PairingCode { service_name: "muhatap-test".into(), password: "test".into() },
                spawn: idle_task,
                autostart: |_| Ok(()),
                start_tab: MainTab::Contacts,
                start_downloads: false,
            }
        }

        /// A first start; `phone` decides whether the downloads are needed.
        fn harness(dir: &std::path::Path, phone: bool) -> Harness<'static, World> {
            let hooks = hooks();
            let mut config = Config::default();
            config.phone.enabled = phone;
            config.transcription.model = "small".into();
            let paths = Paths::under(dir.join("cfg"), dir.join("local"));
            let wizard = Wizard::new(&hooks, true);
            let connection = if phone { Connection::NeedsAdb } else { Connection::Off };
            let w = World { wizard, config, connection, paths, hooks, out: Vec::new(), fonts: false };
            Harness::builder().with_size(egui::vec2(820.0, 1400.0)).build_state(
                |ctx, w: &mut World| {
                    if !w.fonts {
                        theme::install_fonts(ctx);
                        theme::apply(ctx);
                        w.fonts = true;
                        ctx.request_repaint();
                        return;
                    }
                    let World { wizard, config, connection, paths, hooks, out, .. } = w;
                    // As in the app: the language is the applied config's, so a pick switches the screen at once.
                    let mut env = WizardEnv { lang: config.ui_language, connection, config, paths, hooks };
                    egui::CentralPanel::default().show(ctx, |ui| wizard.ui(ui, &mut env, out));
                },
                w,
            )
        }

        fn applied(out: &[Command]) -> Option<&Config> {
            out.iter().rev().find_map(|c| match c {
                Command::ApplyConfig(c) => Some(c.as_ref()),
                _ => None,
            })
        }

        #[test]
        fn the_language_applies_at_once() {
            let dir = tempfile::tempdir().unwrap();
            let mut h = harness(dir.path(), false);
            h.run_steps(3);
            h.get_by_label("Devam");
            h.get_by_label("English").click();
            h.run_steps(2);
            assert_eq!(h.state().config.ui_language, UiLanguage::En);
            assert!(applied(&h.state().out).is_none(), "saved by the last step only");
            // The untouched default profile follows the language, so the card's buttons are English too.
            assert_eq!(Some(&h.state().config.profile), Profile::preset("general", UiLanguage::En).as_ref());
            h.get_by_label("Continue").click();
            h.run_steps(2);
            h.get_by_label("What will you use Muhatap for?");
        }

        #[test]
        fn a_preset_is_taken_at_once() {
            let dir = tempfile::tempdir().unwrap();
            let mut h = harness(dir.path(), false);
            h.run_steps(3);
            h.get_by_label("Devam").click();
            h.run_steps(2);
            h.get_by_label("Emlak").click();
            h.run_steps(2);
            assert_eq!(Some(&h.state().config.profile), Profile::preset("real-estate", UiLanguage::Tr).as_ref());
            assert!(!h.state().wizard.ask_profile, "the question closes");
            assert!(h.query_by_label("Emlak").is_none());
        }

        #[test]
        fn without_a_phone_setup_ends_with_start_at_sign_in() {
            let dir = tempfile::tempdir().unwrap();
            let mut h = harness(dir.path(), true);
            h.run_steps(3);
            h.get_by_label("Devam").click();
            h.run_steps(2);
            h.get_by_label("Şimdilik genel kalsın").click();
            h.run_steps(2);
            assert!(h.state().out.is_empty(), "nothing is written for 'later'");
            h.get_by_label("Telefonsuz kullan").click();
            h.run_steps(2);
            assert!(!h.state().config.phone.enabled);
            // No downloads without a phone: the last step comes at once, with start at sign-in ticked.
            assert!(h.query_by_label_contains("İndir (").is_none());
            h.get_by_label("Kurulumu bitir").click();
            h.run_steps(2);
            assert_eq!(applied(&h.state().out).map(|c| (c.autostart, c.phone.enabled)), Some((true, false)));
            assert!(!h.state().wizard.first_run_active());
            assert!(h.state_mut().wizard.take_finished());
        }

        /// The core writes config.toml on every apply (and on its own when a phone connects), and only `setup_done`
        /// ends the first start. So the last step sends every answer with it, and nothing goes before.
        #[test]
        fn the_answers_are_written_only_by_the_last_step() {
            let dir = tempfile::tempdir().unwrap();
            let mut h = harness(dir.path(), false);
            h.run_steps(3);
            h.get_by_label("English").click();
            h.run_steps(2);
            h.get_by_label("Continue").click();
            h.run_steps(2);
            h.get_by_label("Real estate").click();
            h.run_steps(2);
            h.get_by_label("Use without a phone").click();
            h.run_steps(2);
            // A download that finished during the questions would restart the engine: that waits too.
            let mut out = Vec::new();
            h.state_mut().wizard.apply(&Config::default(), true, &mut out);
            assert!(out.is_empty() && h.state().out.is_empty(), "nothing is sent before the last step");
            assert!(!h.state().config.setup_done);

            h.get_by_label("Finish setup").click();
            h.run_steps(2);
            let c = applied(&h.state().out).expect("the last step sends the settings");
            assert_eq!(
                (c.ui_language, c.profile.name.as_str(), c.phone.enabled, c.setup_done),
                (UiLanguage::En, "real-estate", false, true)
            );
            assert!(matches!(h.state().out.last(), Some(Command::RestartEngine)), "{:?}", h.state().out);
            // After the first start a change goes to the core at once.
            let mut out = Vec::new();
            h.state_mut().wizard.apply(&Config::default(), false, &mut out);
            assert!(matches!(out.as_slice(), [Command::ApplyConfig(_)]));
        }

        #[test]
        fn with_a_phone_one_button_downloads_everything() {
            let dir = tempfile::tempdir().unwrap();
            let mut h = harness(dir.path(), true);
            h.run_steps(3);
            h.get_by_label("Devam").click();
            h.run_steps(2);
            h.get_by_label("Şimdilik genel kalsın").click();
            h.run_steps(2);
            h.get_by_label("Telefonla kullan").click();
            h.run_steps(3);
            // adb 12 MB + CPU engine 20 MB + small 181 MB.
            h.get_by_label("İndir (≈ 213 MB)").click();
            h.run_steps(2);
            let w = &h.state().wizard;
            assert!(w.adb_job.is_some() && w.engine_job.is_some() && w.model_job.is_some(), "all three start");
            assert_eq!(w.targets.len(), 3);
            h.get_by_label("Toplam");

            // A failure is a plain sentence with "Try again" and the technical text folded away.
            let task = h.state().wizard.adb_job.as_ref().unwrap().task.clone();
            task.progress
                .set_state(DownloadState::Failed("downloading Android platform-tools: HTTP 403 from x".into()));
            h.run_steps(2);
            // platform-tools come from Google: the sentence does not blame GitHub.
            h.get_by_label_contains("Sunucu indirmeye izin vermedi");
            assert!(h.query_by_label_contains("GitHub").is_none());
            h.get_by_label("Ayrıntıları göster");
            assert!(h.query_by_label_contains("HTTP 403").is_none(), "the raw error is folded");
        }

        #[test]
        fn finishing_writes_autostart_only_when_ticked() {
            let dir = tempfile::tempdir().unwrap();
            let mut h = harness(dir.path(), false);
            h.state_mut().wizard.ask_language = false;
            h.state_mut().wizard.ask_profile = false;
            h.state_mut().wizard.ask_phone = false;
            h.state_mut().hooks.autostart = |enabled| {
                assert!(!enabled, "an unticked box must not register the start at sign-in");
                Ok(())
            };
            h.run_steps(3);
            h.get_by_label("Windows'a girdiğimde Muhatap'ı başlat").click();
            h.run_steps(2);
            h.get_by_label("Kurulumu bitir").click();
            h.run_steps(2);
            assert_eq!(applied(&h.state().out).map(|c| c.autostart), Some(false));
        }

        /// The catalog's two usual models.
        fn two_models() -> Vec<ModelInfo> {
            let turbo = ModelInfo {
                id: "large-v3-turbo",
                file: "ggml-large-v3-turbo.bin",
                size_mb: 574,
                bytes: 1,
                sha256: "",
                note: "Best accuracy, GPU",
                cpu_friendly: false,
            };
            let mut list = models();
            list.push(turbo);
            list
        }

        #[test]
        fn a_first_start_offers_the_model_for_this_computer() {
            let mut hooks = hooks();
            hooks.models = two_models;
            let config = Config::default();
            assert_eq!(config.transcription.model, "large-v3-turbo", "the default must not count as a choice");
            let mut wizard = Wizard::new(&hooks, true);
            *wizard.gpu.lock().unwrap() = Some(false);
            assert_eq!(wizard.model_choice(&config), "small");
            assert_eq!(wizard.estimated_mb(Step::Model, &config), 181);
            *wizard.gpu.lock().unwrap() = Some(true);
            assert_eq!(wizard.model_choice(&config), "large-v3-turbo");
            // An installed model stays, and after the first start the setting is the user's own choice.
            *wizard.gpu.lock().unwrap() = Some(false);
            wizard.probe.models = vec!["large-v3-turbo".into()];
            assert_eq!(wizard.model_choice(&config), "large-v3-turbo");
            assert!(wizard.model_done(&config));
            let later = Wizard::new(&hooks, false);
            assert_eq!(later.model_choice(&config), "large-v3-turbo");
        }

        #[test]
        fn finishing_without_a_gpu_saves_the_small_model() {
            let dir = tempfile::tempdir().unwrap();
            let mut h = harness(dir.path(), false);
            let w = h.state_mut();
            w.config.transcription.model = Config::default().transcription.model;
            w.wizard.models = two_models();
            w.wizard.gpu_started = true;
            *w.wizard.gpu.lock().unwrap() = Some(false);
            w.wizard.ask_language = false;
            w.wizard.ask_profile = false;
            w.wizard.ask_phone = false;
            h.run_steps(3);
            h.get_by_label("Kurulumu bitir").click();
            h.run_steps(2);
            assert_eq!(applied(&h.state().out).map(|c| c.transcription.model.as_str()), Some("small"));
        }
    }

    #[test]
    fn turkish_windows_starts_in_turkish_and_everything_else_in_english() {
        assert_eq!(language_for_langid(Some(0x041f)), UiLanguage::Tr);
        assert_eq!(language_for_langid(Some(0x0409)), UiLanguage::En);
        assert_eq!(language_for_langid(Some(0x0407)), UiLanguage::En);
        assert_eq!(language_for_langid(None), UiLanguage::En);
    }

    #[test]
    fn download_failures_get_a_plain_reason() {
        let github = "installing the speech engine: querying https://api.github.com/repos/x/releases: GitHub request \
                      limit reached until 14:05";
        assert_eq!(failure_key(github), "wiz.err_rate");
        assert_eq!(failure_key("HTTP 403 from https://github.com/ggml-org/whisper.cpp/releases/x.zip"), "wiz.err_rate");
        // Other servers: the cause is not GitHub, and usually not a request limit either.
        let model = "downloading the speech model: HTTP 403 from https://huggingface.co/x/resolve/main/ggml-small.bin";
        assert_eq!(failure_key(model), "wiz.err_refused");
        assert_eq!(failure_key("HTTP 429 from https://dl.google.com/android/repository/x.zip"), "wiz.err_refused");
        assert_eq!(
            failure_key("writing C:\\x.part: There is not enough space on the disk. (os error 112)"),
            "wiz.err_disk"
        );
        assert_eq!(failure_key("SHA-256 mismatch for x: expected a, got b"), "wiz.err_checksum");
        assert_eq!(failure_key("connecting to https://dl.google.com/x"), "wiz.err_network");
        assert_eq!(failure_key("the platform-tools zip does not contain platform-tools/adb.exe"), "wiz.failed");
    }

    #[test]
    fn sizes_read_as_mb_or_gb() {
        assert_eq!(size_text(213), "213 MB");
        assert_eq!(size_text(1326), "1.3 GB");
    }

    #[test]
    fn progress_text_formats_percent_size_and_speed() {
        let s = progress_text(310 * 1_048_576, 740 * 1_048_576, 8 * 1_048_576);
        assert_eq!(s, "42%  \u{b7}  310.0 / 740.0 MB  \u{b7}  8.0 MB/s");
        assert_eq!(progress_text(1_048_576, 0, 0), "1.0 MB");
    }
}
