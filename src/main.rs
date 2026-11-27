// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use muhatap::config::{Config, UiLanguage};
use muhatap::control::{self, Server, Start};
use muhatap::core::Core;
use muhatap::ui::i18n::t;
use muhatap::{cli, paths::Paths, ui};

/// The language and log file the failure boxes use, known once the paths and settings are read.
static FAILURE_CONTEXT: OnceLock<(UiLanguage, PathBuf)> = OnceLock::new();

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A CLI verb as the first argument runs the command line and exits, before the instance guard and any window.
    if args.first().is_some_and(|a| cli::is_verb(a)) {
        std::process::exit(cli::main_with(&args));
    }
    muhatap::update::note_start(&args);
    install_panic_hook();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            // Nothing before the window may fail silently: the user would see the app simply not start. Right after
            // an update the previous version watches this start instead: it puts itself back and says so.
            log::error!("startup failed: {:#}", failure.error);
            let quiet = muhatap::update::fail_without_box();
            if quiet {
                log::error!("ending at once so the previous version, which watches this start, is put back");
            }
            log::logger().flush();
            if !quiet {
                fatal_box(&failure.message());
            }
            ExitCode::FAILURE
        }
    }
}

/// A failure before or while starting the window.
struct Failure {
    error: anyhow::Error,
    /// The settings file that could not be read, when that is the cause.
    config_file: Option<PathBuf>,
}

impl Failure {
    /// Plain words for the box; the technical detail goes to the log.
    fn message(&self) -> String {
        let (lang, log) = failure_context();
        let log = log.display().to_string();
        match &self.config_file {
            Some(file) => {
                t(lang, "fatal.config").replace("{file}", &file.display().to_string()).replace("{path}", &log)
            }
            None => t(lang, "fatal.startup").replace("{path}", &log),
        }
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self { error, config_file: None }
    }
}

fn run(args: &[String]) -> Result<(), Failure> {
    let mut opts = ui::RunOptions {
        demo: args.iter().any(|a| a == "--demo"),
        demo_audio: args.iter().position(|a| a == "--demo-audio").and_then(|i| args.get(i + 1)).map(Into::into),
        minimized: args.iter().any(|a| a == "--minimized"),
        first_run: false,
    };

    let paths = Paths::detect()?;
    paths.ensure()?;
    // The language of a failure box: the settings' if they read, else Turkish (the app's first language).
    let config = Config::load(&paths.config_file);
    let lang = config.as_ref().map_or(UiLanguage::Tr, |c| c.ui_language);
    let _ = FAILURE_CONTEXT.set((lang, muhatap::logging::log_file(&paths.logs_dir)));

    // One instance per user and app folder. A second start asks the running one to show its window and exits; it
    // does not touch the log (rotating it would cut the running instance's file). Dropping the server at the end
    // removes the control file.
    let server = match Server::start(&paths.control_file)? {
        Start::Started(s) => s,
        Start::AlreadyRunning => {
            if !control::request_show(&paths.control_file) {
                eprintln!("Muhatap is already running but did not answer; its window may still be opening");
            }
            return Ok(());
        }
    };
    muhatap::logging::init(&paths.logs_dir);
    // After an update the previous process may still be closing: wait for it, then remove the `.old` exes it left.
    muhatap::update::after_start(args);
    // An engine build switched while the engine was running waits aside until nothing runs from it.
    muhatap::setup::install::remove_leftovers(&paths);
    let slot = server.slot();

    let config = config.map_err(|error| Failure { error, config_file: Some(paths.config_file.clone()) })?;
    // Not "no config.toml": the core writes one on its own when a phone connects during the setup.
    opts.first_run = !config.setup_done;
    log::info!("Muhatap {} starting", env!("CARGO_PKG_VERSION"));
    let factory: ui::BackendFactory = Box::new(move |config, paths, repaint| {
        let core = Core::start(config, paths.clone(), repaint);
        slot.set(control::app_handler(core.state(), core.sender(), paths));
        slot.set_show(control::show_hook(core.sender()));
        Box::new(core)
    });
    let result = ui::run_with(config, paths, opts, ui::Hooks::default(), factory);
    drop(server);
    // The window closed for an update: start the new version now that the control socket is free.
    muhatap::update::relaunch_if_scheduled();
    result.map_err(Failure::from)
}

fn failure_context() -> (UiLanguage, PathBuf) {
    FAILURE_CONTEXT.get().cloned().unwrap_or_else(|| (UiLanguage::Tr, PathBuf::from("muhatap.log")))
}

/// Logs every panic with its thread, place and backtrace, then tells the user once, in their language, where the
/// log is. The default hook still runs (it prints to the console of a debug build). Right after an update a panic in
/// any thread ends the process instead: the previous version watches this start and is put back on a failed exit,
/// which a box left open, or a broken thread in a process that keeps running, would hide.
fn install_panic_hook() {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let place = info.location().map(ToString::to_string).unwrap_or_default();
        let trace = std::backtrace::Backtrace::force_capture();
        log::error!("panic in thread '{name}' at {place}: {what}\n{trace}");
        log::logger().flush();
        default(info);
        if muhatap::update::fail_without_box() {
            log::error!("a panic right after an update: ending now so the previous version is put back");
            log::logger().flush();
            std::process::exit(101);
        }
        if !SHOWN.swap(true, Ordering::SeqCst) {
            let (lang, log) = failure_context();
            fatal_box(&t(lang, "fatal.panic").replace("{path}", &log.display().to_string()));
        }
    }));
}

/// A native message box (Windows); stderr elsewhere.
fn fatal_box(text: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (lang, _) = failure_context();
        let (body, title) = (wide(text), wide(t(lang, "fatal.title")));
        // SAFETY: both strings are NUL-terminated and outlive the call; no owner window.
        unsafe {
            MessageBoxW(std::ptr::null_mut(), body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR | MB_SETFOREGROUND);
        }
    }
    eprintln!("{text}");
}
