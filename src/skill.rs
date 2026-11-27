//! The agent skill (`SKILL.md`) that teaches Claude Code and Codex how to drive the Muhatap CLI.
//!
//! The text is embedded in the executable. It is written to the agents' skill folders only when the user asks for it
//! in Settings and confirms; nothing here runs at startup and the CLI never calls [`install`] (`muhatap skill` only
//! prints the text).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::store::archive::write_atomic;

/// The skill as embedded; `{{EXE}}` stands for the executable's absolute path.
pub const TEMPLATE: &str = include_str!("../assets/skill/SKILL.md");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Claude,
    Codex,
}

impl Target {
    pub const ALL: [Self; 2] = [Self::Claude, Self::Codex];

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    /// `<home>/.claude/skills/muhatap/SKILL.md` or `<home>/.codex/skills/muhatap/SKILL.md`.
    pub fn file(self, home: &Path) -> PathBuf {
        let root = match self {
            Self::Claude => ".claude",
            Self::Codex => ".codex",
        };
        home.join(root).join("skills").join("muhatap").join("SKILL.md")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    NotInstalled,
    Installed,
    /// A file exists but differs from the embedded text (older version or edited).
    Outdated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetStatus {
    pub target: Target,
    pub file: PathBuf,
    pub state: State,
}

/// The skill text with the executable path filled in (forward slashes work in bash and PowerShell alike).
///
/// When `muhatap-cli.exe` sits next to `exe`, its path is used instead: it is a console program, so shells wait for
/// it and report real exit codes, which the windowed `muhatap.exe` cannot offer in PowerShell and cmd.
pub fn render(exe: &Path) -> String {
    let exe = console_companion(exe);
    TEMPLATE.replace("{{EXE}}", &exe.display().to_string().replace('\\', "/"))
}

/// The `muhatap-cli.exe` next to `exe` when it exists, else `exe` itself.
fn console_companion(exe: &Path) -> PathBuf {
    exe.parent().map(|dir| dir.join("muhatap-cli.exe")).filter(|cli| cli.is_file()).unwrap_or_else(|| exe.to_path_buf())
}

/// The user's home folder: `USERPROFILE` on Windows, `HOME` elsewhere, then the OS's idea of it.
pub fn home_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        home_from(std::env::var_os("USERPROFILE"), std::env::var_os("HOME"))
    } else {
        home_from(std::env::var_os("HOME"), None)
    }
    .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()))
}

fn home_from(first: Option<OsString>, second: Option<OsString>) -> Option<PathBuf> {
    [first, second].into_iter().flatten().find(|v| !v.is_empty()).map(PathBuf::from)
}

/// The running executable's path without Windows' `\\?\` prefix.
pub fn current_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("muhatap"));
    let text = exe.display().to_string();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
}

/// Per-target installed state, compared with the text that would be written now.
pub fn status(home: &Path, exe: &Path) -> Vec<TargetStatus> {
    let want = render(exe);
    Target::ALL
        .iter()
        .map(|&target| {
            let file = target.file(home);
            let state = match std::fs::read_to_string(&file) {
                Ok(have) if normalise(&have) == normalise(&want) => State::Installed,
                Ok(_) => State::Outdated,
                Err(_) => State::NotInstalled,
            };
            TargetStatus { target, file, state }
        })
        .collect()
}

fn normalise(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// Writes the skill for each target (creating folders) and returns the files written. Only the UI calls this, after
/// the user confirmed the listed folders.
pub fn install(home: &Path, exe: &Path, targets: &[Target]) -> Result<Vec<PathBuf>> {
    let text = render(exe);
    let mut written = Vec::new();
    for &target in targets {
        let file = target.file(home);
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        write_atomic(&file, text.as_bytes())?;
        written.push(file);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_prefers_the_console_companion_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let gui = dir.path().join("muhatap.exe");
        assert!(render(&gui).contains("muhatap.exe\" <verb>"));
        std::fs::write(dir.path().join("muhatap-cli.exe"), b"x").unwrap();
        let text = render(&gui);
        assert!(text.contains("muhatap-cli.exe\" <verb>"), "{text}");
        assert!(!text.contains("muhatap.exe\" <verb>"));
    }

    #[test]
    fn template_is_a_short_skill_with_frontmatter() {
        assert!(TEMPLATE.starts_with("---\nname: muhatap\ndescription: "));
        assert!(TEMPLATE.lines().count() < 80, "{} lines", TEMPLATE.lines().count());
        assert!(TEMPLATE.contains("{{EXE}}"));
        let text = render(Path::new(r"C:\Apps\Muhatap\muhatap.exe"));
        assert!(text.contains("\"C:/Apps/Muhatap/muhatap.exe\" <verb>"));
        assert!(!text.contains("{{EXE}}"));
    }

    #[test]
    fn install_status_and_outdated_in_a_temp_home() {
        let home = tempfile::tempdir().unwrap();
        let exe = Path::new("D:/x/muhatap.exe");
        assert!(status(home.path(), exe).iter().all(|s| s.state == State::NotInstalled));

        let written = install(home.path(), exe, &[Target::Claude]).unwrap();
        assert_eq!(written, [home.path().join(".claude").join("skills").join("muhatap").join("SKILL.md")]);
        let st = status(home.path(), exe);
        assert_eq!(st[0].state, State::Installed);
        assert_eq!(st[1].state, State::NotInstalled);
        assert!(!home.path().join(".codex").exists());

        // A different exe path (moved app) or an edited file reads as outdated; installing again fixes it.
        assert_eq!(status(home.path(), Path::new("D:/y/muhatap.exe"))[0].state, State::Outdated);
        install(home.path(), exe, &Target::ALL).unwrap();
        assert!(status(home.path(), exe).iter().all(|s| s.state == State::Installed));
        std::fs::write(Target::Codex.file(home.path()), "old").unwrap();
        assert_eq!(status(home.path(), exe)[1].state, State::Outdated);
    }

    #[test]
    fn home_prefers_the_first_non_empty_variable() {
        assert_eq!(home_from(Some("A".into()), Some("B".into())), Some(PathBuf::from("A")));
        assert_eq!(home_from(Some("".into()), Some("B".into())), Some(PathBuf::from("B")));
        assert_eq!(home_from(None, None), None);
    }
}
