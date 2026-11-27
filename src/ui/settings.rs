//! Settings screen. OWNER: ui agent (the Updates section's content is `super::updates`).
//!
//! Sections, top to bottom: General, Contact list, Profile, Phone, Transcription, Agents, Updates, About. Fields a
//! salesperson rarely needs sit in a folded "Advanced" group inside their section, so the first look shows only plain
//! choices. The contact list block only shows what is in use; "Import a list" opens `super::import`.
//!
//! The form edits a draft [`Config`] (plus text buffers for the one-item-per-line lists). Saving builds a clean config,
//! applies autostart and returns it for the app to send as `Command::ApplyConfig`. The interface language is the
//! exception: a click applies it at once, so the screen switches while the user looks at it.

use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui;
use eframe::egui::{ComboBox, RichText, ScrollArea, TextEdit, Ui};

use super::autostart;
use super::card::open_folder;
use super::i18n::t;
use super::import;
use super::setup_wizard::{Download, Probe};
use super::theme::{self, GREEN, MUTED, RED, WARN};
use super::updates::UpdatePanel;
use crate::config::{Config, ContactColumns, DialMode, EngineChoice, PRESETS, Profile, UiLanguage};
use crate::paths::Paths;
use crate::setup::catalog::{EngineVariant, ModelInfo};
use crate::skill::{self, State, Target, TargetStatus};
use crate::update::Updater;

/// Speech languages offered in the drop-down: (Whisper code, i18n key).
const LANGUAGES: [(&str, &str); 3] = [("tr", "lang.tr"), ("en", "lang.en"), ("auto", "lang.auto")];
/// The project's public pages, opened in the browser from Settings > About.
const PROJECT_URL: &str = "https://github.com/kemalbal/Muhatap";
const ISSUES_URL: &str = "https://github.com/kemalbal/Muhatap/issues/new/choose";
const LICENSE_URL: &str = "https://github.com/kemalbal/Muhatap/blob/main/LICENSE";
/// Rough download sizes of the engine builds, for the "Download" button (the wizard uses the same figures).
const ENGINE_CPU_MB: u32 = 20;
const ENGINE_CUDA_MB: u32 = 740;
/// The agent skill files are looked at again after this long while the Agents section is open.
const AGENTS_REFRESH: Duration = Duration::from_secs(5);

/// Everything the settings screen needs from the app for one frame.
pub struct SettingsEnv<'a> {
    pub lang: UiLanguage,
    pub models: &'a [ModelInfo],
    pub paths: &'a Paths,
    /// The update worker, once it runs (Settings > Updates).
    pub updater: Option<&'a Updater>,
    /// What is installed (engine build, models), so the pickers can say it.
    pub probe: &'a Probe,
    /// Writes Windows' start-at-sign-in entry ([`autostart::ensure`]); tests and the preview pass a no-op.
    pub autostart: fn(bool) -> anyhow::Result<()>,
}

/// The draft being edited.
pub struct SettingsForm {
    cfg: Config,
    interests: String,
    reached: String,
    not_reached: String,
    statuses: String,
    data_dir: String,
    summary: String,
    /// The config the draft started from; the draft is "dirty" when it builds to something else.
    base: Config,
    /// TOML of `base`.
    baseline: String,
    /// Result of the last save: `Ok` or the i18n key of a plain sentence.
    status: Option<Result<(), &'static str>>,
    /// A click asked to apply this interface language at once.
    language_now: Option<UiLanguage>,
    /// A download asked for by the engine or model picker; the app hands it to the wizard.
    download: Option<Download>,
    /// The last "does this folder have the contacts file?" answer: (folder typed, file found).
    data_check: Option<(String, bool)>,
    /// The confirm dialog for writing the agent skill is open.
    agents_confirm: bool,
    /// Skill files as last looked at, and when (read only while the Agents section is open).
    agents_cache: Option<(Instant, Vec<TargetStatus>)>,
    /// Result of the last skill install: `Ok` (with the files written) or the i18n key of a plain sentence.
    agents_result: Option<Result<String, &'static str>>,
    /// Settings > Updates (check result, rollback note, "Return to previous version" confirmation).
    updates: UpdatePanel,
    /// "Import a list" was clicked; the app opens the import dialog.
    import_request: bool,
}

impl SettingsForm {
    pub fn new(cfg: &Config) -> Self {
        let mut form = Self {
            cfg: cfg.clone(),
            interests: String::new(),
            reached: String::new(),
            not_reached: String::new(),
            statuses: String::new(),
            data_dir: String::new(),
            summary: String::new(),
            base: cfg.clone(),
            baseline: String::new(),
            status: None,
            language_now: None,
            download: None,
            data_check: None,
            agents_confirm: false,
            agents_cache: None,
            agents_result: None,
            updates: UpdatePanel::default(),
            import_request: false,
        };
        form.load(cfg);
        form
    }

    /// Replaces the draft with `cfg`.
    fn load(&mut self, cfg: &Config) {
        self.cfg = cfg.clone();
        self.cfg.autostart = autostart::is_enabled();
        self.interests = cfg.profile.interests.join("\n");
        self.reached = cfg.profile.outcomes_reached.join("\n");
        self.not_reached = cfg.profile.outcomes_not_reached.join("\n");
        self.statuses = cfg.profile.statuses.join("\n");
        self.data_dir = cfg.data_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        self.summary = cfg.summary.command.clone().unwrap_or_default();
        self.base = self.build();
        self.baseline = to_toml(&self.base);
    }

    /// Puts a preset's lists into the draft (saved with the rest of the form).
    fn use_profile(&mut self, p: &Profile) {
        self.cfg.profile = p.clone();
        self.interests = p.interests.join("\n");
        self.reached = p.outcomes_reached.join("\n");
        self.not_reached = p.outcomes_not_reached.join("\n");
        self.statuses = p.statuses.join("\n");
    }

    /// The draft as a clean config: trimmed lists, empty text turned into `None`.
    fn build(&self) -> Config {
        let mut c = self.cfg.clone();
        c.profile.interests = lines(&self.interests);
        c.profile.outcomes_reached = lines(&self.reached);
        c.profile.outcomes_not_reached = lines(&self.not_reached);
        c.profile.statuses = lines(&self.statuses);
        c.data_dir = Some(self.data_dir.trim()).filter(|s| !s.is_empty()).map(Into::into);
        c.summary.command = Some(self.summary.trim().to_string()).filter(|s| !s.is_empty());
        c.default_country_code = self.cfg.default_country_code.trim().trim_start_matches('+').to_string();
        c
    }

    pub fn is_dirty(&self) -> bool {
        to_toml(&self.build()) != self.baseline
    }

    /// Takes over a config changed elsewhere (the wizard installed a model) unless the user is mid-edit. A draft that
    /// now equals the applied config is clean again (the user picked a model and downloaded it from here).
    pub fn sync_if_clean(&mut self, applied: &Config) {
        let mut applied = applied.clone();
        applied.autostart = self.cfg.autostart;
        let applied_toml = to_toml(&applied);
        if applied_toml == self.baseline {
            return;
        }
        if !self.is_dirty() || to_toml(&self.build()) == applied_toml {
            self.load(&applied);
        }
    }

    /// A download the engine or model picker asked for, once.
    pub fn take_download(&mut self) -> Option<Download> {
        self.download.take()
    }

    /// Settings > Contact list asked for the import dialog; the app opens it and this clears the request.
    pub fn take_import_request(&mut self) -> bool {
        std::mem::take(&mut self.import_request)
    }

    /// Takes over contact settings saved by the import dialog without touching the rest of the draft, so a later
    /// Save of other fields does not put the old list back.
    pub fn set_contacts(&mut self, contacts: &ContactColumns) {
        self.cfg.contacts = contacts.clone();
        self.base.contacts = contacts.clone();
        self.baseline = to_toml(&self.base);
    }

    /// Draws the form. Returns the config to apply when the user pressed Save, or picked an interface language
    /// (that one config is the applied one with only the language changed).
    pub fn ui(&mut self, ui: &mut Ui, env: &SettingsEnv, applied: &Config) -> Option<Config> {
        let l = env.lang;
        let footer = 48.0;
        ScrollArea::vertical()
            .max_height((ui.available_height() - footer).max(120.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.general(ui, l, env, applied);
                self.contact_list(ui, l, env, applied);
                self.profile(ui, l);
                self.phone(ui, l);
                ui.add_enabled_ui(self.cfg.phone.enabled, |ui| self.transcription(ui, l, env));
                self.agents(ui, l);
                self.updates.ui(ui, l, &mut self.cfg.update, env.updater);
                self.about(ui, l, env, applied);
            });
        ui.separator();
        let saved = self.footer(ui, env, applied);
        match self.language_now.take() {
            Some(lang) => Some(self.apply_language(lang, applied)),
            None => saved,
        }
    }

    /// The applied config with only the language changed; the draft follows without losing what the user typed.
    fn apply_language(&mut self, lang: UiLanguage, applied: &Config) -> Config {
        let mut now = applied.clone();
        super::set_language(&mut now, lang);
        let draft_profile = self.build().profile;
        super::set_language(&mut self.base, lang);
        self.baseline = to_toml(&self.base);
        self.cfg.ui_language = lang;
        // Lists still equal to the applied preset follow the language like the applied profile does.
        if draft_profile == applied.profile && now.profile != applied.profile {
            self.use_profile(&now.profile);
        }
        now
    }

    fn general(&mut self, ui: &mut Ui, l: UiLanguage, env: &SettingsEnv, applied: &Config) {
        theme::panel(ui, |ui| {
            ui.label(theme::section(t(l, "set.general")));
            field(ui, t(l, "set.language"), |ui| {
                for (code, name) in [(UiLanguage::Tr, "Türkçe"), (UiLanguage::En, "English")] {
                    if theme::chip(ui, name, self.cfg.ui_language == code).clicked() && code != applied.ui_language {
                        self.language_now = Some(code);
                    }
                }
            });
            ui.checkbox(&mut self.cfg.autostart, t(l, "set.autostart"));
            ui.label(theme::hint(t(l, "set.autostart_hint")));
            let folder = applied.data_dir(env.paths);
            field(ui, t(l, "set.data_dir"), |ui| {
                ui.label(theme::muted(folder.display().to_string()));
                if theme::button(ui, t(l, "set.open_folder")).clicked() {
                    open_folder(&folder);
                }
            });
            ui.label(theme::hint(t(l, "set.data_dir_hint")));
            advanced(ui, l, "general", |ui| {
                field(ui, t(l, "set.data_dir_change"), |ui| {
                    let hint = env.paths.default_data_dir.display().to_string();
                    let edit = TextEdit::singleline(&mut self.data_dir).hint_text(theme::muted(hint));
                    ui.add(edit.desired_width(f32::INFINITY));
                });
                if self.data_dir_lacks_contacts(&applied.contacts.file) {
                    ui.label(RichText::new(t(l, "set.data_missing")).color(WARN).size(13.0));
                }
                field(ui, t(l, "set.country"), |ui| {
                    ui.add(TextEdit::singleline(&mut self.cfg.default_country_code).desired_width(60.0).char_limit(4));
                    ui.label(theme::hint(t(l, "set.country_hint")));
                });
            });
        });
    }

    /// True when the typed data folder exists as text but holds no contacts file (a typo would open an empty list).
    /// The disk is asked once per typed value.
    fn data_dir_lacks_contacts(&mut self, file: &str) -> bool {
        let typed = self.data_dir.trim().to_string();
        if typed.is_empty() {
            return false;
        }
        match &self.data_check {
            Some((checked, found)) if *checked == typed => !found,
            _ => {
                let found = Path::new(&typed).join(file).is_file();
                self.data_check = Some((typed, found));
                !found
            }
        }
    }

    /// The contact list in use (file and mapped columns, as applied) and the button to import another one.
    fn contact_list(&mut self, ui: &mut Ui, l: UiLanguage, env: &SettingsEnv, applied: &Config) {
        let file = applied.data_dir(env.paths).join(&applied.contacts.file);
        theme::panel(ui, |ui| {
            ui.label(theme::section(t(l, "imp.set_title")));
            field(ui, t(l, "imp.set_file"), |ui| {
                ui.add(egui::Label::new(RichText::new(file.display().to_string()).monospace().size(12.5)).wrap());
            });
            field(ui, t(l, "imp.set_columns"), |ui| {
                ui.add(egui::Label::new(theme::hint(import::columns_line(l, &applied.contacts))).wrap());
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if theme::primary_button(ui, t(l, "imp.open_button")).clicked() {
                    self.import_request = true;
                }
                if theme::button(ui, t(l, "set.open_folder")).clicked() {
                    open_folder(file.parent().unwrap_or(&file));
                }
            });
        });
    }

    fn profile(&mut self, ui: &mut Ui, l: UiLanguage) {
        theme::panel(ui, |ui| {
            ui.label(theme::section(t(l, "set.profile")));
            field(ui, t(l, "set.preset"), |ui| {
                for (id, tr, en) in PRESETS {
                    let label = if l == UiLanguage::Tr { tr } else { en };
                    if theme::chip(ui, label, self.cfg.profile.name.trim() == id).clicked()
                        && let Some(p) = Profile::preset(id, l)
                    {
                        self.use_profile(&p);
                    }
                }
            });
            ui.label(theme::hint(t(l, "set.preset_hint")));
            list_editor(ui, t(l, "set.interests"), t(l, "set.interests_hint"), &mut self.interests, "interests");
            list_editor(ui, t(l, "set.outcomes_reached"), t(l, "set.outcomes_hint"), &mut self.reached, "reached");
            let (title, hint) = (t(l, "set.outcomes_not_reached"), t(l, "set.outcomes_nr_hint"));
            list_editor(ui, title, hint, &mut self.not_reached, "not_reached");
            list_editor(ui, t(l, "set.statuses"), t(l, "set.statuses_hint"), &mut self.statuses, "statuses");
            ui.checkbox(&mut self.cfg.profile.plus_room_counts, t(l, "set.plus_rooms"));
            advanced(ui, l, "profile", |ui| {
                field(ui, t(l, "set.my_name"), |ui| {
                    ui.add(TextEdit::singleline(&mut self.cfg.profile.name).desired_width(220.0));
                });
                ui.label(theme::hint(t(l, "set.my_name_hint")));
            });
        });
    }

    fn phone(&mut self, ui: &mut Ui, l: UiLanguage) {
        theme::panel(ui, |ui| {
            let phone = &mut self.cfg.phone;
            ui.label(theme::section(t(l, "set.phone")));
            ui.checkbox(&mut phone.enabled, t(l, "set.phone_enabled"));
            if !phone.enabled {
                ui.label(theme::hint(t(l, "set.phone_off_hint")));
            }
            ui.add_enabled_ui(phone.enabled, |ui| {
                field(ui, t(l, "set.dial_mode"), |ui| {
                    let label = |m: DialMode| match m {
                        DialMode::Dial => t(l, "dial.dial"),
                        DialMode::Call => t(l, "dial.call"),
                        DialMode::Off => t(l, "dial.off"),
                    };
                    let combo = ComboBox::from_id_salt("dial-mode").selected_text(label(phone.dial_mode)).width(260.0);
                    combo.show_ui(ui, |ui| {
                        for m in [DialMode::Dial, DialMode::Call, DialMode::Off] {
                            ui.selectable_value(&mut phone.dial_mode, m, label(m));
                        }
                    });
                });
            });
        });
    }

    fn transcription(&mut self, ui: &mut Ui, l: UiLanguage, env: &SettingsEnv) {
        let mut download = None;
        theme::panel(ui, |ui| {
            let tr = &mut self.cfg.transcription;
            ui.label(theme::section(t(l, "set.transcription")));
            ui.checkbox(&mut tr.enabled, t(l, "set.tr_enabled"));
            ui.add_enabled_ui(tr.enabled, |ui| {
                ui.checkbox(&mut tr.live, t(l, "set.tr_live"));
                ui.checkbox(&mut tr.after_call, t(l, "set.tr_after"));
                ui.checkbox(&mut tr.contacts_only, t(l, "set.tr_contacts_only"));
                ui.label(theme::hint(t(l, "set.tr_contacts_only_hint")));
                field(ui, t(l, "set.tr_language"), |ui| {
                    let shown = LANGUAGES.iter().find(|(c, _)| *c == tr.language).map(|(_, k)| t(l, k)).unwrap_or("?");
                    ComboBox::from_id_salt("stt-language").selected_text(shown).show_ui(ui, |ui| {
                        for (code, key) in LANGUAGES {
                            ui.selectable_value(&mut tr.language, code.to_string(), t(l, key));
                        }
                    });
                });
                if let Some(d) = engine_picker(ui, l, &mut tr.engine, env.probe) {
                    download = Some(d);
                }
                if let Some(d) = model_picker(ui, l, &mut tr.model, env) {
                    download = Some(d);
                }
            });
            advanced(ui, l, "transcription", |ui| {
                ui.label(theme::hint(t(l, "set.tr_prompt")));
                let prompt = TextEdit::multiline(&mut self.cfg.transcription.prompt).desired_rows(2);
                ui.add(prompt.desired_width(f32::INFINITY));
                field(ui, t(l, "set.summary"), |ui| {
                    // No cloud command as the example: the hint below says where the transcript goes.
                    let placeholder = theme::muted(t(l, "set.summary_placeholder"));
                    let edit = TextEdit::singleline(&mut self.summary).hint_text(placeholder);
                    ui.add(edit.desired_width(f32::INFINITY));
                });
                ui.label(theme::hint(t(l, "set.summary_hint")));
            });
        });
        if download.is_some() {
            self.download = download;
        }
    }

    /// The agent skill, folded: shows the installed state per target and installs only after the user confirms.
    fn agents(&mut self, ui: &mut Ui, l: UiLanguage) {
        theme::panel(ui, |ui| {
            egui::CollapsingHeader::new(theme::section(t(l, "set.agents"))).id_salt("settings-agents").show(ui, |ui| {
                self.agents_body(ui, l);
            });
        });
    }

    fn agents_body(&mut self, ui: &mut Ui, l: UiLanguage) {
        ui.label(theme::hint(t(l, "set.agents_hint")));
        let Some(home) = skill::home_dir() else {
            ui.label(RichText::new(t(l, "set.agents_no_home")).color(RED));
            return;
        };
        let exe = skill::current_exe();
        // Reading the files and rendering the skill text every frame would be wasted work.
        if self.agents_cache.as_ref().is_none_or(|(at, _)| at.elapsed() > AGENTS_REFRESH) {
            self.agents_cache = Some((Instant::now(), skill::status(&home, &exe)));
        }
        let statuses = self.agents_cache.as_ref().map(|(_, s)| s.clone()).unwrap_or_default();
        for s in &statuses {
            let (key, color) = match s.state {
                State::NotInstalled => ("set.agents_state_none", MUTED),
                State::Installed => ("set.agents_state_ok", GREEN),
                // After an update the old file is simply out of date: worth a look, not an error.
                State::Outdated => ("set.agents_state_old", WARN),
            };
            ui.horizontal(|ui| {
                ui.label(format!("{}:", s.target.label()));
                ui.label(RichText::new(t(l, key)).color(color)).on_hover_text(s.file.display().to_string());
            });
        }
        let any_outdated = statuses.iter().any(|s| s.state == State::Outdated);
        let all_installed = statuses.iter().all(|s| s.state == State::Installed);
        let label = if any_outdated { t(l, "set.agents_update") } else { t(l, "set.agents_install") };
        if ui.add_enabled(!all_installed, egui::Button::new(label)).clicked() {
            self.agents_confirm = true;
        }
        match &self.agents_result {
            Some(Ok(files)) => {
                ui.label(RichText::new(format!("{}: {files}", t(l, "set.agents_done"))).color(GREEN));
            }
            Some(Err(key)) => {
                ui.label(RichText::new(t(l, key)).color(RED));
            }
            None => {}
        }
        if self.agents_confirm {
            self.agents_confirm_window(ui, l, &home, &exe, &statuses);
        }
    }

    fn agents_confirm_window(
        &mut self,
        ui: &mut Ui,
        l: UiLanguage,
        home: &Path,
        exe: &Path,
        statuses: &[TargetStatus],
    ) {
        let mut open = true;
        let mut install = false;
        egui::Window::new(t(l, "set.agents_confirm_title")).collapsible(false).resizable(false).open(&mut open).show(
            ui.ctx(),
            |ui| {
                ui.label(t(l, "set.agents_confirm_body"));
                for s in statuses {
                    let dir = s.file.parent().map(|d| d.display().to_string()).unwrap_or_default();
                    ui.label(RichText::new(format!("{}: {dir}", s.target.label())).monospace());
                }
                ui.horizontal(|ui| {
                    if ui.button(t(l, "set.agents_do_install")).clicked() {
                        install = true;
                    }
                    if ui.button(t(l, "common.cancel")).clicked() {
                        self.agents_confirm = false;
                    }
                });
            },
        );
        if !open {
            self.agents_confirm = false;
        }
        if install {
            self.agents_confirm = false;
            self.agents_cache = None;
            self.agents_result = Some(match skill::install(home, exe, &Target::ALL) {
                Ok(files) => Ok(files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")),
                Err(e) => {
                    log::warn!("writing the agent skill: {e:#}");
                    Err("set.agents_failed")
                }
            });
        }
    }

    /// Version, licence, links and the two folders a beta tester is asked for.
    fn about(&mut self, ui: &mut Ui, l: UiLanguage, env: &SettingsEnv, applied: &Config) {
        theme::panel(ui, |ui| {
            ui.label(theme::section(t(l, "set.about")));
            ui.label(format!("Muhatap  \u{b7}  {} {}", t(l, "set.version"), env!("CARGO_PKG_VERSION")));
            ui.label(theme::muted(t(l, "set.opensource")));
            ui.horizontal_wrapped(|ui| {
                ui.hyperlink_to(t(l, "set.project"), PROJECT_URL);
                ui.hyperlink_to(t(l, "set.report"), ISSUES_URL);
                ui.hyperlink_to(t(l, "set.license"), LICENSE_URL);
            });
            ui.horizontal_wrapped(|ui| {
                if theme::button(ui, t(l, "set.open_logs")).clicked() {
                    open_folder(&env.paths.logs_dir);
                }
                if theme::button(ui, t(l, "set.open_data")).clicked() {
                    open_folder(&applied.data_dir(env.paths));
                }
            });
            ui.label(theme::hint(t(l, "set.third_party")));
        });
    }

    /// Save / discard buttons and the result of the last save.
    fn footer(&mut self, ui: &mut Ui, env: &SettingsEnv, applied: &Config) -> Option<Config> {
        let l = env.lang;
        let dirty = self.is_dirty();
        let mut saved = None;
        ui.horizontal(|ui| {
            let save = egui::Button::new(theme::bold(t(l, "set.save")).color(theme::ON_ACCENT)).fill(theme::ACCENT);
            if ui.add_enabled(dirty, save).clicked() {
                saved = Some(self.save(env.autostart));
            }
            if ui.add_enabled(dirty, egui::Button::new(t(l, "set.discard"))).clicked() {
                self.load(applied);
                self.status = None;
            }
            if dirty {
                ui.label(theme::hint(t(l, "set.unsaved")));
            } else {
                match &self.status {
                    Some(Ok(())) => {
                        ui.label(RichText::new(t(l, "set.saved")).color(GREEN));
                    }
                    Some(Err(key)) => {
                        ui.label(RichText::new(t(l, key)).color(RED));
                    }
                    None => {}
                }
            }
        });
        saved
    }

    /// Applies autostart, rebases the draft on the built config and returns it.
    fn save(&mut self, set_autostart: fn(bool) -> anyhow::Result<()>) -> Config {
        let cfg = self.build();
        self.status = Some(Ok(()));
        if autostart::is_enabled() != cfg.autostart
            && let Err(e) = set_autostart(cfg.autostart)
        {
            log::warn!("autostart: {e:#}");
            self.status = Some(Err("set.autostart_failed"));
        }
        let mut rebased = cfg.clone();
        rebased.autostart = autostart::is_enabled();
        self.load(&rebased);
        cfg
    }
}

/// The engine choice with what is installed next to it; a choice whose build is missing offers its download.
fn engine_picker(ui: &mut Ui, l: UiLanguage, engine: &mut EngineChoice, probe: &Probe) -> Option<Download> {
    let variant_key = |v: EngineVariant| match v {
        EngineVariant::Cuda12 => "engine.cuda",
        EngineVariant::Cpu => "engine.cpu",
    };
    let label = |c: EngineChoice| {
        let (key, variant) = match c {
            EngineChoice::Auto => ("engine.auto", None),
            EngineChoice::Cuda => ("engine.cuda", Some(EngineVariant::Cuda12)),
            EngineChoice::Cpu => ("engine.cpu", Some(EngineVariant::Cpu)),
        };
        match variant {
            Some(v) if probe.engine_variant == Some(v) => format!("{}  \u{b7}  {}", t(l, key), t(l, "set.installed")),
            _ => t(l, key).to_string(),
        }
    };
    let mut download = None;
    field(ui, t(l, "set.tr_engine"), |ui| {
        ComboBox::from_id_salt("stt-engine").selected_text(label(*engine)).width(300.0).show_ui(ui, |ui| {
            for c in [EngineChoice::Auto, EngineChoice::Cuda, EngineChoice::Cpu] {
                ui.selectable_value(engine, c, label(c));
            }
        });
    });
    let wanted = match *engine {
        EngineChoice::Auto => None,
        EngineChoice::Cuda => Some(EngineVariant::Cuda12),
        EngineChoice::Cpu => Some(EngineVariant::Cpu),
    };
    ui.horizontal_wrapped(|ui| {
        match probe.engine_variant {
            Some(v) => ui.label(theme::hint(format!("{}: {}", t(l, "set.engine_installed"), t(l, variant_key(v))))),
            None => ui.label(RichText::new(t(l, "set.engine_missing")).color(WARN).size(13.0)),
        };
        // A build that is not there would silently run the other one (or nothing): offer it.
        if let Some(v) = wanted.filter(|v| probe.engine_variant != Some(*v)) {
            let mb = if v == EngineVariant::Cuda12 { ENGINE_CUDA_MB } else { ENGINE_CPU_MB };
            if theme::button(ui, &format!("{} (\u{2248} {mb} MB)", t(l, "set.download"))).clicked() {
                download = Some(Download::Engine(v));
            }
        }
    });
    download
}

/// The model choice with size and installed mark; a model that is not installed offers its download.
fn model_picker(ui: &mut Ui, l: UiLanguage, model: &mut String, env: &SettingsEnv) -> Option<Download> {
    let installed = |id: &str| env.probe.models.iter().any(|m| m == id);
    let label = |m: &ModelInfo| {
        let mut s = format!("{}  \u{b7}  {} MB", m.id, m.size_mb);
        if installed(m.id) {
            s = format!("{s}  \u{b7}  {}", t(l, "set.installed"));
        }
        s
    };
    let mut download = None;
    field(ui, t(l, "set.tr_model"), |ui| {
        let shown = env.models.iter().find(|m| m.id == model.as_str()).map(label).unwrap_or_else(|| model.clone());
        ComboBox::from_id_salt("stt-model").selected_text(shown).width(300.0).show_ui(ui, |ui| {
            for m in env.models {
                let note = super::i18n::model_note(l, m);
                ui.selectable_value(model, m.id.to_string(), format!("{}  {note}", label(m)));
            }
        });
    });
    if let Some(m) = env.models.iter().find(|m| m.id == model.as_str()).filter(|m| !installed(m.id)) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(t(l, "set.model_missing")).color(WARN).size(13.0));
            if theme::button(ui, &format!("{} ({} MB)", t(l, "set.download"), m.size_mb)).clicked() {
                download = Some(Download::Model(m.id.to_string()));
            }
        });
    }
    download
}

/// A folded "Advanced" group for fields most users never need.
fn advanced(ui: &mut Ui, l: UiLanguage, id: &str, add: impl FnOnce(&mut Ui)) {
    egui::CollapsingHeader::new(theme::hint(t(l, "set.advanced"))).id_salt(("advanced", id)).show(ui, add);
}

/// One settings row: a fixed-width label and the control.
pub(super) fn field(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui(egui::vec2(160.0, 24.0), |ui| {
            ui.set_min_width(160.0);
            ui.label(theme::hint(label));
        });
        add(ui);
    });
}

/// A multi-line editor for a one-item-per-line list.
fn list_editor(ui: &mut Ui, title: &str, hint: &str, text: &mut String, id: &str) {
    ui.label(theme::hint(title));
    let edit = TextEdit::multiline(text).id_salt(id).desired_rows(3).hint_text(theme::muted(hint));
    ui.add(edit.desired_width(f32::INFINITY));
}

/// Non-empty trimmed lines.
fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

fn to_toml(cfg: &Config) -> String {
    toml::to_string(cfg).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;

    struct World {
        form: SettingsForm,
        applied: Config,
        saved: Option<Config>,
        paths: Paths,
        probe: Probe,
        models: Vec<ModelInfo>,
        fonts: bool,
    }

    fn harness(dir: &Path, probe: Probe) -> Harness<'static, World> {
        // Saving applies autostart; keep the machine's own setting so the test changes nothing outside.
        let applied = Config { autostart: autostart::is_enabled(), ..Config::default() };
        let paths = Paths::under(dir.join("cfg"), dir.join("local"));
        let models = vec![
            ModelInfo {
                id: "large-v3-turbo",
                file: "a.bin",
                size_mb: 574,
                bytes: 1,
                sha256: "",
                note: "Best",
                cpu_friendly: false,
            },
            ModelInfo {
                id: "small",
                file: "b.bin",
                size_mb: 181,
                bytes: 1,
                sha256: "",
                note: "Good",
                cpu_friendly: true,
            },
        ];
        let w = World { form: SettingsForm::new(&applied), applied, saved: None, paths, probe, models, fonts: false };
        Harness::builder().with_size(egui::vec2(900.0, 4000.0)).build_state(
            |ctx, w: &mut World| {
                if !w.fonts {
                    theme::install_fonts(ctx);
                    theme::apply(ctx);
                    w.fonts = true;
                    ctx.request_repaint();
                    return;
                }
                let World { form, applied, saved, paths, probe, models, .. } = w;
                let env = SettingsEnv {
                    lang: applied.ui_language,
                    models,
                    paths,
                    updater: None,
                    probe,
                    autostart: |_| Ok(()),
                };
                egui::CentralPanel::default().show(ctx, |ui| {
                    if let Some(c) = form.ui(ui, &env, applied) {
                        *applied = c.clone();
                        *saved = Some(c);
                    }
                });
            },
            w,
        )
    }

    /// Switching to the real-estate preset with a click and saving it.
    #[test]
    fn a_preset_is_picked_and_saved_with_clicks() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = harness(dir.path(), Probe::default());
        h.run_steps(3);
        assert!(!h.state().form.is_dirty());
        h.get_by_label("Emlak").click();
        h.run_steps(2);
        assert!(h.state().form.is_dirty(), "the pick is a draft until saved");
        h.get_all_by_label("Kaydet").last().expect("the save button").click();
        h.run_steps(2);
        let saved = h.state().saved.clone().expect("saving returns the config");
        assert_eq!(saved.profile, Profile::preset("real-estate", UiLanguage::Tr).unwrap());
        assert!(!h.state().form.is_dirty());
    }

    /// The language applies with the click, without Save, and keeps the rest of the draft.
    #[test]
    fn the_language_applies_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = harness(dir.path(), Probe::default());
        h.run_steps(3);
        h.state_mut().form.cfg.default_country_code = "49".into();
        h.get_by_label("English").click();
        h.run_steps(3);
        let saved = h.state().saved.clone().expect("the language is applied");
        assert_eq!(saved.ui_language, UiLanguage::En);
        assert_eq!(saved.default_country_code, "90", "only the language is applied");
        assert_eq!(saved.profile, Profile::preset("general", UiLanguage::En).unwrap());
        h.get_by_label("About");
        assert!(h.state().form.is_dirty(), "the typed country code is still a draft");
    }

    /// Power-user fields are folded away; About has the version, licence and links.
    #[test]
    fn advanced_fields_are_folded_and_about_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = harness(dir.path(), Probe::default());
        h.run_steps(3);
        assert!(h.query_by_label("Profil adı").is_none(), "the profile id is under Advanced");
        assert!(h.query_by_label("Özet komutu").is_none(), "the summary command is under Advanced");
        h.get_by_label_contains("GPL-3.0-or-later");
        h.get_by_label("Sorun bildir");
        h.get_by_label("Günlük klasörünü aç");
        h.get_all_by_label("Gelişmiş").next().expect("an Advanced group").click();
        h.run_steps(2);
        h.get_by_label("Ülke kodu");
    }

    /// A model that is not installed says so and offers its download.
    #[test]
    fn a_missing_model_offers_its_download() {
        let dir = tempfile::tempdir().unwrap();
        let probe =
            Probe { adb: true, engine: true, engine_variant: Some(EngineVariant::Cpu), models: vec!["small".into()] };
        let mut h = harness(dir.path(), probe);
        h.run_steps(3);
        // The default model is large-v3-turbo, which this probe does not have.
        h.get_by_label("İndir (574 MB)").click();
        h.run_steps(2);
        assert_eq!(h.state_mut().form.take_download(), Some(Download::Model("large-v3-turbo".into())));
        h.get_by_label_contains("İşlemci (CPU)");
    }

    #[test]
    fn lines_are_trimmed_and_blank_ones_dropped() {
        assert_eq!(lines(" 1+1 \n\n 2+1\r\n  \nD\u{fc}kkan"), vec!["1+1", "2+1", "D\u{fc}kkan"]);
    }
}
