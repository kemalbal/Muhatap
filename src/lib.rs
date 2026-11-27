//! Muhatap — see who you're talking to.
//!
//! When a call rings or is placed on an Android phone, Muhatap opens a caller card on the desktop, transcribes the
//! call live and records the outcome. Nothing is installed on the phone: a small dex runs in the `adb shell`
//! (uid 2000) through `app_process`. See `docs/design.md`.
//!
//! Module map:
//! - [`phone`]: adb runner, device discovery/pairing, the on-phone watcher/recorder and their line protocol.
//! - [`store`]: user data on disk — contacts CSV (column-mapped), call log, personal list, transcripts.
//! - [`stt`]: speech-to-text — utterance segmenter, whisper.cpp server backend, live and post-call transcription.
//! - [`setup`]: first-run downloads (platform-tools, whisper engine, models) with progress reporting.
//! - [`core`]: the orchestrator — call state machine, background threads, shared [`core::AppState`].
//! - [`update`]: in-app updates from the GitHub releases (token, check, verified install).
//! - [`ui`]: the egui desktop app — status window, setup wizard, settings and the always-on-top caller card.

pub mod cli;
pub mod config;
pub mod control;
pub mod core;
pub mod followup;
pub mod leads;
pub mod logging;
pub mod paths;
pub mod phone;
pub mod setup;
pub mod skill;
pub mod store;
pub mod stt;
pub mod ui;
pub mod update;

/// Spawned child processes must not flash a console window on Windows (the app itself has no console).
pub fn hide_console(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Makes `child` end when Muhatap ends, however it ends (closed window, crash, killed from Task Manager), not only
/// when its owner is dropped. On Windows the child joins a job object whose last handle is ours and that kills its
/// processes when that handle closes. Returns false when the job could not be set up (the child still runs; only the
/// guarantee is lost) and on other systems, where it does nothing.
///
/// Only for helpers Muhatap alone uses (`whisper-server`). Never for adb: an adb client may fork the adb server, which
/// other programs on the computer share, and the job would take the server down with Muhatap.
pub fn end_with_this_process(child: &std::process::Child) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use std::sync::OnceLock;
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        };

        // One job for the whole process. Its handle is never closed: the system closes it when we exit, and that
        // close is what kills the members. Kept as an integer because a raw handle is neither Send nor Sync.
        static JOB: OnceLock<usize> = OnceLock::new();
        let job = *JOB.get_or_init(|| {
            // SAFETY: plain Win32 calls; `info` is a zeroed POD struct of the size passed; the handle is checked.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return 0;
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if set == 0 {
                    CloseHandle(job);
                    return 0;
                }
                job as usize
            }
        });
        if job == 0 {
            return false;
        }
        // SAFETY: `child` owns a live process handle for the duration of the call; the job handle is never closed.
        unsafe { AssignProcessToJobObject(job as HANDLE, child.as_raw_handle() as HANDLE) != 0 }
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        false
    }
}
