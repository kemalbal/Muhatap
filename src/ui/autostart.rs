//! Start at login (Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Muhatap` = `"<exe>" --minimized`).
//! OWNER: ui agent.

use anyhow::Result;

#[cfg(windows)]
mod imp {
    use anyhow::{Context, Result};
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "Muhatap";

    /// The value written to the Run key: the quoted exe path and `--minimized`.
    fn command() -> Result<String> {
        let exe = std::env::current_exe().context("cannot find own executable")?;
        Ok(format!("\"{}\" --minimized", exe.display()))
    }

    pub fn stored() -> Option<String> {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_READ)
            .and_then(|k| k.get_value::<String, _>(VALUE))
            .ok()
    }

    pub fn is_enabled() -> bool {
        stored().is_some_and(|stored| command().is_ok_and(|current| super::same_command(&stored, &current)))
    }

    pub fn set(enabled: bool) -> Result<()> {
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_WRITE)
            .context("cannot open the Run registry key")?;
        if enabled {
            key.set_value(VALUE, &command()?).context("cannot write the autostart entry")?;
        } else if let Err(e) = key.delete_value(VALUE) {
            // Removing an entry that is not there is fine.
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e).context("cannot remove the autostart entry");
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    use anyhow::Result;

    pub fn stored() -> Option<String> {
        None
    }

    pub fn is_enabled() -> bool {
        false
    }

    pub fn set(_enabled: bool) -> Result<()> {
        Ok(())
    }
}

/// True when the autostart entry exists and starts this very executable. An entry left behind by a copy in another
/// folder (the portable folder was moved) does not count: it would start nothing, or an old version.
pub fn is_enabled() -> bool {
    imp::is_enabled()
}

/// Adds (for this executable) or removes the autostart entry.
pub fn set(enabled: bool) -> Result<()> {
    imp::set(enabled)
}

/// Makes the entry match `enabled`, writing only when something differs: an enabled entry that points at another
/// folder is rewritten for this executable, and a disabled one is removed only when it exists. Run at every start
/// while autostart is on, so moving the program folder does not silently stop the start at sign-in.
pub fn ensure(enabled: bool) -> Result<()> {
    if enabled && !is_enabled() {
        log::info!("writing the start-at-sign-in entry for this executable");
        set(true)
    } else if !enabled && imp::stored().is_some() {
        set(false)
    } else {
        Ok(())
    }
}

/// Windows paths are case-insensitive, so `C:\Muhatap` and `c:\muhatap` start the same program.
fn same_command(stored: &str, current: &str) -> bool {
    stored.trim().eq_ignore_ascii_case(current.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_folder_is_not_the_same_command() {
        let here = r#""C:\Tools\Muhatap\muhatap.exe" --minimized"#;
        assert!(same_command(here, here));
        assert!(same_command(&here.to_lowercase(), here));
        assert!(!same_command(r#""D:\Old\Muhatap\muhatap.exe" --minimized"#, here));
    }
}
