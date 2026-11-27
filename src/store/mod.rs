//! User data on disk, all plain CSV/text so it can be opened in Excel and synced by any cloud folder.
//!
//! Files in the data folder:
//! - `contacts.csv` (name configurable) — the user's own list; Muhatap reads it through `ContactColumns` and only
//!   appends rows (it never rewrites the user's columns or order).
//! - `calls.csv` — one row per call handled on a card (Muhatap's own schema, see [`calllog::CallRecord`]).
//! - `calls.pending.csv` — rows `calls.csv` did not take yet (another program held it), written there at the next
//!   try and removed once empty; `calls.pending.writing` while they are written. See [`CallLog::write_rows`].
//! - `calls.pending.more.csv` — rows neither `calls.csv` nor a held `calls.pending.csv` took; the next write of the
//!   waiting rows takes them in (`calls.pending.more.writing` meanwhile).
//! - `calls.unsaved.csv` — rows `calls.csv` can never take as it is (a broken header, a character its encoding cannot
//!   hold), with the reason, for the user to move by hand; Muhatap never deletes it.
//! - `notes.csv` — append-only free-text notes about a contact (`time,number,name,note,source`), see [`notes`].
//! - `personal.csv` — numbers marked "personal": no card, no transcription.
//! - `calls/<YYYY-MM>/<YYYY-MM-DD_HHMMSS>_<number>/` — the call archive: `call.wav`, `transcript.txt`, `live.txt`,
//!   `summary.txt` and `call.json` per call, see [`archive`].
//!
//! Writers take a lock file (`<file>.lock`, stale after 60 s) so several Muhatap instances or other tools can share
//! the folder.
//!
//! OWNER: store agent.

pub mod archive;
pub mod calllog;
pub mod contacts;
pub mod encoding;
pub mod history;
pub mod lock;
pub mod notes;
pub mod personal;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

pub use calllog::{CallLog, CallRecord, Direction};
pub use contacts::{Contact, ContactBook, ContactKey};
pub use history::{HistoryData, HistoryEvent, HistoryInfo, load_history};
pub use lock::LockError;
pub use notes::{Note, NoteLog};
pub use personal::PersonalList;

/// How long [`replace_file`] keeps trying while another program holds the target.
const REPLACE_RETRY_FOR: Duration = Duration::from_secs(3);

/// A data file could not be replaced because another program holds it open (Excel, a script reading it, an
/// antivirus or sync client). Shown to the user in plain words; the runtime translates it.
#[derive(Debug)]
pub struct FileBusy {
    pub path: PathBuf,
    pub source: std::io::Error,
}

impl FileBusy {
    /// The file's name without its folder.
    pub fn name(&self) -> String {
        self.path.file_name().map_or_else(|| self.path.display().to_string(), |n| n.to_string_lossy().into_owned())
    }
}

impl std::fmt::Display for FileBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is open in another program (Excel?); close it and save again", self.name())
    }
}

impl std::error::Error for FileBusy {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

impl FileBusy {
    /// The [`FileBusy`] somewhere in `e`'s chain.
    pub fn find(e: &anyhow::Error) -> Option<&FileBusy> {
        e.chain().find_map(|c| c.downcast_ref::<FileBusy>())
    }
}

/// Whether an IO error is a temporary hold by another program: access denied or a sharing / lock violation.
fn held_by_another_program(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Renames `tmp` over `target`. On Windows the rename fails while any program holds `target` open without sharing
/// deletes (Excel, Python's `open`, antivirus and sync clients); those holds are usually short, so the rename is
/// retried with a growing pause for about three seconds. When it still fails `tmp` is removed and the error is
/// [`FileBusy`].
pub fn replace_file(tmp: &Path, target: &Path) -> Result<()> {
    let deadline = std::time::Instant::now() + REPLACE_RETRY_FOR;
    let mut pause = Duration::from_millis(20);
    loop {
        match std::fs::rename(tmp, target) {
            Ok(()) => return Ok(()),
            Err(e) if held_by_another_program(&e) && std::time::Instant::now() < deadline => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(400));
            }
            Err(e) => {
                let _ = std::fs::remove_file(tmp);
                if held_by_another_program(&e) {
                    return Err(FileBusy { path: target.to_path_buf(), source: e }.into());
                }
                return Err(e).with_context(|| format!("replacing {}", target.display()));
            }
        }
    }
}

/// Replaces `path` with `bytes` safely: writes `<path>.tmp`, flushes it to the disk, renames it over `path`
/// ([`replace_file`]) and flushes the folder entry where the system allows it. A power cut then leaves the old file
/// or the new one, never an empty or half-written one.
pub fn write_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(bytes)?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    replace_file(&tmp, path)?;
    sync_dir(path);
    Ok(())
}

/// Flushes the directory entry of `path` (Unix). Windows cannot open a folder as a file without extra flags and
/// NTFS journals the rename itself, so there it does nothing.
fn sync_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Whether the file is empty or its last byte is a newline (so a record can be appended directly).
pub(crate) fn ends_with_newline(file: &mut std::fs::File) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_replace_swaps_the_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        std::fs::write(&path, b"old").unwrap();
        write_replace(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(!dir.path().join("calls.csv.tmp").exists());
    }

    /// Windows: a reader that does not share deletes (Excel, Python's `open`) blocks the rename. A short hold is
    /// waited out; a long one ends in a plain `FileBusy` and no temp file is left behind.
    #[cfg(windows)]
    #[test]
    fn a_file_held_open_by_another_program_is_retried_then_reported() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        std::fs::write(&path, b"old").unwrap();
        let hold = |for_ms: u64| {
            let f = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&path).unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(for_ms));
                drop(f);
            })
        };
        let brief = hold(300);
        write_replace(&path, b"new").unwrap();
        brief.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");

        let long = hold(4_500);
        let e = write_replace(&path, b"newer").unwrap_err();
        assert!(FileBusy::find(&e).is_some(), "{e:#}");
        assert!(format!("{e}").contains("contacts.csv is open in another program"), "{e}");
        assert!(!dir.path().join("contacts.csv.tmp").exists());
        long.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }
}
