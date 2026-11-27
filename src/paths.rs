//! Where Muhatap keeps its files: everything in the program's own folder, next to `muhatap.exe`, so the install
//! stays in one place and can be moved or deleted as a whole.
//!
//! - `config.toml`
//! - `tools\` (platform-tools), `engine\` (whisper.cpp), `models\`, `logs\`
//! - `data\`: contacts, call log, transcripts, unless `Config::data_dir` names another folder. Pointing it at a synced
//!   folder (Google Drive, OneDrive) lets several computers share one contact list.
//! - `control.json`: how the CLI finds the running app. Never in the data folder.
//!
//! If the program's folder cannot be written (Program Files), the config goes to `%APPDATA%\Muhatap\` and the rest to
//! `%LOCALAPPDATA%\Muhatap\`. Those per-user folders stay in use when such an install is moved to a folder that can be
//! written (the update advice for protected folders) and the new folder has no `config.toml` of its own: the settings,
//! contacts, calls, engine and models are found where they are instead of a fresh setup starting. Setting
//! `MUHATAP_HOME` puts everything under that folder instead (development).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

const CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Clone)]
pub struct Paths {
    pub config_file: PathBuf,
    pub tools_dir: PathBuf,
    pub engine_dir: PathBuf,
    pub models_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub default_data_dir: PathBuf,
    /// `{port, token, pid, version}` of the running app, for the CLI. Program folder, never the data folder.
    pub control_file: PathBuf,
}

impl Paths {
    pub fn detect() -> Result<Self> {
        if let Some(home) = std::env::var_os("MUHATAP_HOME").filter(|h| !h.is_empty()) {
            let home = PathBuf::from(home);
            return Ok(Self::under(home.clone(), home));
        }
        // Folders are created by `ensure` only when the app needs them; a bare `muhatap-cli help` leaves nothing behind.
        let exe_dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
        // BaseDirs rather than ProjectDirs: ProjectDirs appends `config\` / `data\` on Windows, giving
        // `%LOCALAPPDATA%\Muhatap\data\data`.
        let per_user = directories::BaseDirs::new()
            .map(|dirs| (dirs.config_dir().join("Muhatap"), dirs.data_local_dir().join("Muhatap")));
        Self::choose(exe_dir, per_user).context("no home directory")
    }

    /// The layout for a program in `exe_dir`, with `per_user` = (`%APPDATA%\Muhatap`, `%LOCALAPPDATA%\Muhatap`): the
    /// program's own folder when it can be written, unless it has no `config.toml` while the per-user folder has one.
    /// That is an install from a protected folder that was moved, and its files are still in the per-user folders.
    fn choose(exe_dir: Option<PathBuf>, per_user: Option<(PathBuf, PathBuf)>) -> Option<Self> {
        let has_config = |dir: &Path| dir.join(CONFIG_FILE).is_file();
        let moved_install = |dir: &Path| !has_config(dir) && per_user.as_ref().is_some_and(|(c, _)| has_config(c));
        match exe_dir.filter(|d| writable_dir(d)) {
            Some(dir) if !moved_install(&dir) => Some(Self::under(dir.clone(), dir)),
            _ => per_user.map(|(config, local)| Self::under(config, local)),
        }
    }

    /// Layout under explicit roots (tests and portable mode).
    pub fn under(config_dir: PathBuf, local_dir: PathBuf) -> Self {
        Self {
            config_file: config_dir.join(CONFIG_FILE),
            tools_dir: local_dir.join("tools"),
            engine_dir: local_dir.join("engine"),
            models_dir: local_dir.join("models"),
            logs_dir: local_dir.join("logs"),
            default_data_dir: local_dir.join("data"),
            control_file: local_dir.join("control.json"),
        }
    }

    pub fn ensure(&self) -> Result<()> {
        for d in [&self.tools_dir, &self.engine_dir, &self.models_dir, &self.logs_dir, &self.default_data_dir] {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        if let Some(p) = self.config_file.parent() {
            std::fs::create_dir_all(p)?;
        }
        Ok(())
    }
}

/// True when a file can be written in the existing folder `dir` (the probe file is removed again).
fn writable_dir(dir: &Path) -> bool {
    let probe = dir.join(".muhatap-write-test");
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_writable_folder_passes_and_is_left_clean() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(writable_dir(tmp.path()));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    /// update-release.3: an install moved out of Program Files (as the update advice says) keeps the settings, data,
    /// engine and models it has in the per-user folders instead of starting a fresh setup next to the exe.
    #[test]
    fn a_moved_install_keeps_using_its_per_user_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let (exe_dir, config, local) =
            (tmp.path().join("Programs"), tmp.path().join("Roaming"), tmp.path().join("Local"));
        for d in [&exe_dir, &config, &local] {
            std::fs::create_dir_all(d).unwrap();
        }
        let per_user = || Some((config.clone(), local.clone()));

        // A fresh portable folder with nothing per-user: everything next to the exe.
        let p = Paths::choose(Some(exe_dir.clone()), per_user()).unwrap();
        assert_eq!(p.config_file, exe_dir.join("config.toml"));
        assert_eq!(p.default_data_dir, exe_dir.join("data"));

        // The settings of an install that lived in a protected folder: they are used, not a new empty setup.
        std::fs::write(config.join("config.toml"), "").unwrap();
        let p = Paths::choose(Some(exe_dir.clone()), per_user()).unwrap();
        assert_eq!(p.config_file, config.join("config.toml"));
        assert_eq!((p.default_data_dir, p.engine_dir), (local.join("data"), local.join("engine")));

        // A portable folder with its own settings stays portable.
        std::fs::write(exe_dir.join("config.toml"), "").unwrap();
        let p = Paths::choose(Some(exe_dir.clone()), per_user()).unwrap();
        assert_eq!(p.config_file, exe_dir.join("config.toml"));

        // A folder that cannot be written (here: one that does not exist) uses the per-user folders.
        let p = Paths::choose(Some(tmp.path().join("ProgramFiles")), per_user()).unwrap();
        assert_eq!(p.models_dir, local.join("models"));
        assert!(Paths::choose(None, None).is_none());
    }

    #[test]
    fn a_missing_folder_fails_and_is_not_created() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("nowhere");
        assert!(!writable_dir(&dir));
        assert!(!dir.exists());
    }
}
