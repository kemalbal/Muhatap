//! Installed components: where they live and how to install them.
//!
//! Layout under `Paths`: `tools/platform-tools/adb.exe`, `engine/whisper-server.exe` (+ DLLs, flattened from the
//! zip's `Release/` folder) with `engine/VARIANT` holding "cuda12" or "cpu" and `engine/RELEASE` naming the build,
//! `models/<ggml file>` with `models/<ggml file>.ok` once its SHA-256 was checked.
//! Installs are atomic: extract to a temp folder next to the target, then rename. A component that is running (the
//! speech engine while transcription is on) is replaced too: its files are moved aside to `<folder>.old`, which goes
//! once nothing runs from it ([`remove_leftovers`]).
//!
//! OWNER: setup agent.

use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use super::catalog::{EngineAsset, EngineVariant, ModelInfo, PLATFORM_TOOLS_URL};
use super::download::{self, DownloadState, Progress};
use crate::paths::Paths;

const SERVER_EXE: &str = "whisper-server.exe";
const ADB_EXE: &str = "adb.exe";

pub fn model_path(paths: &Paths, model: &ModelInfo) -> PathBuf {
    paths.models_dir.join(model.file)
}

/// `<model file>.ok`: size and modification time of the file at the moment its SHA-256 matched. Hashing a 574 MB
/// model on every start is too slow, so the check runs once and this record stands for it afterwards.
fn record_path(paths: &Paths, model: &ModelInfo) -> PathBuf {
    paths.models_dir.join(format!("{}.ok", model.file))
}

/// Size and modification time (nanoseconds since 1970) of a file.
fn stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok().filter(fs::Metadata::is_file)?;
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some((meta.len(), mtime))
}

fn read_record(path: &Path) -> Option<(u64, u128)> {
    let text = fs::read_to_string(path).ok()?;
    let value = |key: &str| text.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('=')).map(str::trim);
    Some((value("size")?.parse().ok()?, value("mtime")?.parse().ok()?))
}

/// Writes the record for a model file whose SHA-256 just matched.
fn write_record(paths: &Paths, model: &ModelInfo) -> Result<()> {
    let (size, mtime) = stamp(&model_path(paths, model)).context("the model file is gone")?;
    let text = format!("size={size}\nmtime={mtime}\nsha256={}\n", model.sha256);
    fs::write(record_path(paths, model), text).context("writing the model check record")
}

/// What is known about a model file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCheck {
    Missing,
    /// Its SHA-256 matched and the file has not changed since (same size and modification time).
    Verified,
    /// The right size but never hashed: downloaded by Muhatap 0.1, which kept no record. It counts as installed so
    /// an existing setup keeps working; [`ensure_model_verified`] hashes it once.
    Unchecked,
    /// The wrong size, or changed since it was checked: not this model any more, so a download is offered.
    Changed,
}

/// Cheap (no hashing), so the setup screen may call it often.
pub fn model_check(paths: &Paths, model: &ModelInfo) -> ModelCheck {
    let Some(now) = stamp(&model_path(paths, model)) else { return ModelCheck::Missing };
    match read_record(&record_path(paths, model)) {
        Some(recorded) if recorded == now => ModelCheck::Verified,
        Some(_) => ModelCheck::Changed,
        None if model.bytes == 0 || now.0 == model.bytes => ModelCheck::Unchecked,
        None => ModelCheck::Changed,
    }
}

/// A usable model: verified, or a right-sized file from before checksums (see [`ModelCheck::Unchecked`]).
pub fn model_installed(paths: &Paths, model: &ModelInfo) -> bool {
    matches!(model_check(paths, model), ModelCheck::Verified | ModelCheck::Unchecked)
}

/// Hashes an unchecked model once: a match writes the record, a mismatch deletes the file (it is not the model).
/// Returns whether the model is verified now. Slow for big models: call it off the UI thread.
pub fn ensure_model_verified(paths: &Paths, model: &ModelInfo) -> Result<bool> {
    match model_check(paths, model) {
        ModelCheck::Verified => Ok(true),
        ModelCheck::Missing => Ok(false),
        ModelCheck::Unchecked | ModelCheck::Changed => {
            let path = model_path(paths, model);
            let actual = download::sha256_file(&path)?;
            if actual.eq_ignore_ascii_case(model.sha256) {
                write_record(paths, model)?;
                log::info!("setup: model {} verified (SHA-256 matches)", model.file);
                return Ok(true);
            }
            log::warn!("setup: model {} does not match its SHA-256; removing it so it is downloaded again", model.file);
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            let _ = fs::remove_file(record_path(paths, model));
            Ok(false)
        }
    }
}

/// `Some((server exe, variant))` when the engine is installed.
///
/// A missing or unreadable `VARIANT` marker is treated as the CPU build.
pub fn engine_installed(paths: &Paths) -> Option<(PathBuf, EngineVariant)> {
    let exe = paths.engine_dir.join(SERVER_EXE);
    if !exe.is_file() {
        return None;
    }
    let variant = match fs::read_to_string(paths.engine_dir.join("VARIANT")).as_deref().map(str::trim) {
        Ok("cuda12") => EngineVariant::Cuda12,
        _ => EngineVariant::Cpu,
    };
    Some((exe, variant))
}

/// Muhatap's own adb, if installed.
pub fn adb_installed(paths: &Paths) -> Option<PathBuf> {
    let exe = paths.tools_dir.join("platform-tools").join(ADB_EXE);
    exe.is_file().then_some(exe)
}

pub fn install_model(paths: &Paths, model: &ModelInfo, progress: &Progress, cancel: &AtomicBool) -> Result<PathBuf> {
    install_model_from(paths, model, &model.url(), progress, cancel)
}

fn install_model_from(
    paths: &Paths,
    model: &ModelInfo,
    url: &str,
    progress: &Progress,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    let dest = model_path(paths, model);
    // A file already there (an earlier download, a copied folder) is checked instead of fetched again.
    if !matches!(model_check(paths, model), ModelCheck::Missing) {
        progress.set_state(DownloadState::Verifying);
        if ensure_model_verified(paths, model)? {
            return Ok(dest);
        }
        progress.set_state(DownloadState::Downloading);
    }
    let _ = fs::remove_file(record_path(paths, model));
    download::download(url, &dest, Some(model.sha256).filter(|s| !s.is_empty()), progress, cancel)
        .with_context(|| format!("downloading model {}", model.id))?;
    write_record(paths, model)?;
    Ok(dest)
}

/// Downloads and extracts the engine zip, replacing any previous engine, also while it runs (switching the build from
/// Settings while transcription is on; the caller restarts the engine afterwards). A zip that an earlier attempt left
/// and that matches the release's SHA-256 is used instead of being downloaded again.
pub fn install_engine(paths: &Paths, asset: &EngineAsset, progress: &Progress, cancel: &AtomicBool) -> Result<PathBuf> {
    let zip_path = sibling(&paths.engine_dir, ".zip");
    if !already_downloaded(&zip_path, asset.sha256.as_deref(), progress, cancel) {
        download::download(&asset.url, &zip_path, asset.sha256.as_deref(), progress, cancel)
            .with_context(|| format!("downloading whisper.cpp engine {}", asset.name))?;
    }

    progress.set_state(DownloadState::Extracting);
    let tmp = sibling(&paths.engine_dir, ".tmp");
    let result = (|| {
        reset_dir(&tmp)?;
        extract_zip(&zip_path, &tmp, Layout::Flatten { folder: "Release" }, cancel)?;
        if !tmp.join(SERVER_EXE).is_file() {
            bail!("{} does not contain {SERVER_EXE}", asset.name);
        }
        let removed = remove_other_programs(&tmp)?;
        log::info!("setup: engine {} ({}): {removed} demo/test program(s) not kept", asset.release_tag, asset.name);
        let marker = match asset.variant {
            EngineVariant::Cuda12 => "cuda12",
            EngineVariant::Cpu => "cpu",
        };
        fs::write(tmp.join("VARIANT"), marker).context("writing the VARIANT marker")?;
        fs::write(tmp.join("RELEASE"), release_record(asset)).context("writing the RELEASE record")?;
        replace_dir(&tmp, &paths.engine_dir)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result?;
    let _ = fs::remove_file(&zip_path);
    Ok(paths.engine_dir.join(SERVER_EXE))
}

/// True when `zip` is already there and matches `sha256`: a download whose install failed afterwards (a busy folder,
/// a full disk) is not fetched again on Retry.
fn already_downloaded(zip: &Path, sha256: Option<&str>, progress: &Progress, cancel: &AtomicBool) -> bool {
    let Some(sha256) = sha256.filter(|s| !s.is_empty()) else { return false };
    if !zip.is_file() {
        return false;
    }
    progress.set_state(DownloadState::Verifying);
    match download::sha256_file_cancellable(zip, Some(cancel)) {
        Ok(actual) if actual.eq_ignore_ascii_case(sha256) => {
            log::info!(
                "setup: {} from an earlier attempt matches its SHA-256; not downloading it again",
                zip.display()
            );
            true
        }
        _ => false,
    }
}

/// `engine\RELEASE`: which build is installed (`tag`, `asset`, `sha256`), for support questions and later checks.
fn release_record(asset: &EngineAsset) -> String {
    let sha = asset.sha256.as_deref().unwrap_or("unknown");
    format!("tag={}\nasset={}\nsha256={sha}\n", asset.release_tag, asset.name)
}

/// The engine zip ships whisper.cpp's demos and tests (bench, stream, test-*.exe ...). Muhatap runs only
/// `whisper-server.exe`, so every other `.exe` goes. All DLLs stay: the CPU backends (`ggml-cpu-*.dll`) are loaded at
/// run time by CPU type, so which ones the server needs cannot be told from the files.
fn remove_other_programs(dir: &Path) -> Result<usize> {
    let mut removed = 0;
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".exe") && name != SERVER_EXE && entry.file_type().is_ok_and(|t| t.is_file()) {
            fs::remove_file(entry.path()).with_context(|| format!("removing {}", entry.path().display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn install_platform_tools(paths: &Paths, progress: &Progress, cancel: &AtomicBool) -> Result<PathBuf> {
    install_platform_tools_from(paths, PLATFORM_TOOLS_URL, progress, cancel)
}

fn install_platform_tools_from(paths: &Paths, url: &str, progress: &Progress, cancel: &AtomicBool) -> Result<PathBuf> {
    let target = paths.tools_dir.join("platform-tools");
    let zip_path = paths.tools_dir.join("platform-tools.zip");
    download::download(url, &zip_path, None, progress, cancel).context("downloading Android platform-tools")?;

    progress.set_state(DownloadState::Extracting);
    let tmp = paths.tools_dir.join(".platform-tools.tmp");
    let result = (|| {
        reset_dir(&tmp)?;
        extract_zip(&zip_path, &tmp, Layout::Keep, cancel)?;
        let extracted = tmp.join("platform-tools");
        if !extracted.join(ADB_EXE).is_file() {
            bail!("the platform-tools zip does not contain platform-tools/{ADB_EXE}");
        }
        replace_dir(&extracted, &target)
    })();
    let _ = fs::remove_dir_all(&tmp);
    result?;
    let _ = fs::remove_file(&zip_path);
    Ok(target.join(ADB_EXE))
}

/// How [`extract_zip`] maps archive paths to files.
#[derive(Debug, Clone, Copy)]
pub enum Layout {
    /// Keep the archive's directory structure.
    Keep,
    /// Put every file directly in the target. Only entries below `folder/` are taken when the archive has any;
    /// otherwise all files are.
    Flatten { folder: &'static str },
}

/// Extracts `zip_path` into `target` (created if needed). Entries whose path would escape `target` (zip-slip:
/// `..` components, absolute paths, drive prefixes) make the whole extraction fail.
pub fn extract_zip(zip_path: &Path, target: &Path, layout: Layout, cancel: &AtomicBool) -> Result<()> {
    let file = File::open(zip_path).with_context(|| format!("opening {}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file).with_context(|| format!("reading zip {}", zip_path.display()))?;
    fs::create_dir_all(target).with_context(|| format!("creating {}", target.display()))?;

    // Validate every path up front so a malicious archive writes nothing at all.
    let mut entries: Vec<(usize, PathBuf, bool)> = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).with_context(|| format!("reading zip entry {i}"))?;
        let rel =
            safe_relative_path(entry.name()).with_context(|| format!("unsafe path in zip: {:?}", entry.name()))?;
        entries.push((i, rel, entry.is_dir()));
    }
    let flatten_from = match layout {
        Layout::Flatten { folder } => {
            let folder = Path::new(folder);
            entries.iter().any(|(_, rel, dir)| !dir && rel.starts_with(folder)).then_some(folder)
        }
        Layout::Keep => None,
    };

    for (i, rel, is_dir) in entries {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        if is_dir {
            if matches!(layout, Layout::Keep) {
                fs::create_dir_all(target.join(&rel)).with_context(|| format!("creating {}", rel.display()))?;
            }
            continue;
        }
        let out_rel = match layout {
            Layout::Keep => rel,
            Layout::Flatten { .. } => {
                if flatten_from.is_some_and(|f| !rel.starts_with(f)) {
                    continue;
                }
                match rel.file_name() {
                    Some(name) => PathBuf::from(name),
                    None => continue,
                }
            }
        };
        let out = target.join(&out_rel);
        if let Some(dir) = out.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut entry = archive.by_index(i)?;
        let mut f = File::create(&out).with_context(|| format!("creating {}", out.display()))?;
        io::copy(&mut entry, &mut f).with_context(|| format!("extracting {}", out_rel.display()))?;
    }
    Ok(())
}

/// Normalises a zip entry name to a relative path, rejecting anything that could leave the target directory.
fn safe_relative_path(name: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for comp in Path::new(&name.replace('\\', "/")).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            _ => bail!("path escapes the target directory"),
        }
    }
    // A bare drive letter like "C:foo" is a single Normal component on some platforms; reject colons outright.
    if out.to_string_lossy().contains(':') {
        bail!("path contains a drive prefix");
    }
    Ok(out)
}

/// `<dir><suffix>` next to `dir` (same parent, so renames stay on one volume).
fn sibling(dir: &Path, suffix: &str) -> PathBuf {
    let mut name = dir.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn reset_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("clearing {}", dir.display()))?;
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Suffix of the folder that [`replace_dir`] moves a previous build to, next to its folder.
const OLD: &str = ".old";

/// Puts the extracted `from` in place of `to`. An existing `to` keeps its folder: its entries are moved aside to
/// `<to>.old` and the new ones moved in. Windows refuses to delete a running program, its loaded DLLs and a process's
/// working folder (the speech engine runs from `engine\` with it as its working folder while transcription is on),
/// but it does let those files be moved. So the running program keeps going until it is restarted with the new build,
/// and `<to>.old` is deleted once nothing runs from it. A failure moves everything back.
fn replace_dir(from: &Path, to: &Path) -> Result<()> {
    if !to.exists() {
        return fs::rename(from, to).with_context(|| format!("moving {} to {}", from.display(), to.display()));
    }
    let old = sibling(to, OLD);
    if !remove_unused(&old) {
        bail!("the build before the last one still runs from {} (is something still using it?)", old.display());
    }
    fs::create_dir_all(&old).with_context(|| format!("creating {}", old.display()))?;
    if let Err(e) = move_entries(to, &old) {
        let _ = fs::remove_dir(&old);
        return Err(e);
    }
    if let Err(e) = move_entries(from, to) {
        let _ = move_entries(&old, to);
        let _ = fs::remove_dir(&old);
        return Err(e);
    }
    let _ = fs::remove_dir(from);
    if !remove_unused(&old) {
        log::info!("setup: the previous build still runs from {}; it is removed once it stops", old.display());
        remove_when_unused(old);
    }
    Ok(())
}

/// Moves every entry of `from` into the existing folder `to` (same volume, so each move is a rename). On a failure
/// the entries moved so far go back to `from`.
fn move_entries(from: &Path, to: &Path) -> Result<()> {
    let names = fs::read_dir(from)
        .and_then(|entries| entries.map(|e| e.map(|e| e.file_name())).collect::<io::Result<Vec<_>>>())
        .with_context(|| format!("reading {}", from.display()))?;
    for (i, name) in names.iter().enumerate() {
        if let Err(e) = fs::rename(from.join(name), to.join(name)) {
            for back in &names[..i] {
                let _ = fs::rename(to.join(back), from.join(back));
            }
            let what = from.join(name);
            return Err(e).with_context(|| format!("moving {} (is something still using it?)", what.display()));
        }
    }
    Ok(())
}

/// Deletes `dir`, a previous build that [`replace_dir`] moved aside, unless a program in it still runs: its `.exe`
/// files go first, and once one of them cannot be deleted the rest stays (the running program may still load a DLL
/// from there). True when `dir` is gone.
fn remove_unused(dir: &Path) -> bool {
    if !dir.exists() {
        return true;
    }
    let is_exe = |p: &PathBuf| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe"));
    let programs: Vec<PathBuf> =
        fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.path()).filter(is_exe).collect()).unwrap_or_default();
    if programs.iter().any(|p| fs::remove_file(p).is_err()) {
        return false;
    }
    fs::remove_dir_all(dir).is_ok()
}

/// Tries [`remove_unused`] again in the background for a few minutes: the program still running from `dir` is
/// restarted with the new build right after the install (the speech engine within seconds).
fn remove_when_unused(dir: PathBuf) {
    let spawned = std::thread::Builder::new().name("muhatap-setup-cleanup".into()).spawn(move || {
        for _ in 0..60 {
            std::thread::sleep(Duration::from_secs(5));
            if remove_unused(&dir) {
                log::info!("setup: removed the previous build in {}", dir.display());
                return;
            }
        }
    });
    if let Err(e) = spawned {
        log::debug!("setup: no cleanup thread: {e}");
    }
}

/// Removes the previous engine and platform-tools builds that an install moved aside while they were running. Called
/// at start, before Muhatap runs anything from there; one that something else still runs is left for a later start.
pub fn remove_leftovers(paths: &Paths) {
    for dir in [sibling(&paths.engine_dir, OLD), sibling(&paths.tools_dir.join("platform-tools"), OLD)] {
        if !dir.exists() {
            continue;
        }
        if remove_unused(&dir) {
            log::info!("setup: removed {}, left by an earlier install", dir.display());
        } else {
            log::warn!("setup: {} is still in use; it is removed at a later start", dir.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Cursor, Write};

    use sha2::{Digest, Sha256};
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::setup::catalog;
    use crate::setup::testutil::{TestServer, payload};

    fn make_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in files {
            w.start_file(*name, SimpleFileOptions::default()).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn test_paths(root: &Path) -> Paths {
        Paths::under(root.join("config"), root.join("local"))
    }

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn engine_install_flattens_release_and_replaces_old() {
        let zip = make_zip(&[
            ("Release/whisper-server.exe", b"exe"),
            ("Release/ggml.dll", b"dll"),
            ("Release/sub/extra.dll", b"extra"),
            ("Release/bench.exe", b"demo"),
            ("Release/test-vad.exe", b"test"),
            ("README.txt", b"ignored"),
        ]);
        let sha = hex::encode(Sha256::digest(&zip));
        let srv = TestServer::start(HashMap::from([("/e.zip".to_string(), zip)]), true);
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        paths.ensure().unwrap();
        fs::write(paths.engine_dir.join("stale.dll"), b"old").unwrap();
        assert!(engine_installed(&paths).is_none());

        let asset = EngineAsset {
            variant: EngineVariant::Cuda12,
            release_tag: "b1".into(),
            name: "e.zip".into(),
            url: srv.url("/e.zip"),
            size: 0,
            sha256: Some(sha),
        };
        let p = Progress::default();
        let exe = install_engine(&paths, &asset, &p, &no_cancel()).unwrap();
        assert_eq!(exe, paths.engine_dir.join("whisper-server.exe"));
        assert_eq!(fs::read(paths.engine_dir.join("ggml.dll")).unwrap(), b"dll");
        assert_eq!(fs::read(paths.engine_dir.join("extra.dll")).unwrap(), b"extra");
        assert!(!paths.engine_dir.join("README.txt").exists());
        assert!(!paths.engine_dir.join("stale.dll").exists());
        assert!(!paths.engine_dir.join("Release").is_dir(), "the folder is flattened");
        assert!(!paths.engine_dir.join("bench.exe").exists() && !paths.engine_dir.join("test-vad.exe").exists());
        let release = fs::read_to_string(paths.engine_dir.join("RELEASE")).unwrap();
        assert_eq!(release, format!("tag=b1\nasset=e.zip\nsha256={}\n", asset.sha256.as_deref().unwrap()));
        assert_eq!(engine_installed(&paths), Some((exe, EngineVariant::Cuda12)));
        assert_eq!(p.state(), DownloadState::Extracting);
        // No leftovers next to the engine folder.
        let names: Vec<_> = fs::read_dir(paths.models_dir.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.ends_with(".zip") || n.ends_with(".tmp") || n.ends_with(".old")), "{names:?}");
    }

    /// An engine zip served at `/e.zip` and the asset for it.
    fn engine_asset(files: &[(&str, &[u8])]) -> (TestServer, EngineAsset) {
        let zip = make_zip(files);
        let sha = hex::encode(Sha256::digest(&zip));
        let srv = TestServer::start(HashMap::from([("/e.zip".to_string(), zip)]), true);
        let asset = EngineAsset {
            variant: EngineVariant::Cuda12,
            release_tag: "b2".into(),
            name: "e.zip".into(),
            url: srv.url("/e.zip"),
            size: 0,
            sha256: Some(sha),
        };
        (srv, asset)
    }

    /// update-release.4: Retry after a failed install uses the zip that is already there instead of downloading it
    /// again (here a download could not even connect).
    #[test]
    fn a_verified_zip_from_an_earlier_attempt_is_not_downloaded_again() {
        let zip = make_zip(&[("Release/whisper-server.exe", b"exe")]);
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        paths.ensure().unwrap();
        let zip_path = sibling(&paths.engine_dir, ".zip");
        fs::write(&zip_path, &zip).unwrap();
        let asset = EngineAsset {
            variant: EngineVariant::Cpu,
            release_tag: "b1".into(),
            name: "e.zip".into(),
            url: "http://127.0.0.1:9/e.zip".into(),
            size: 0,
            sha256: Some(hex::encode(Sha256::digest(&zip))),
        };
        install_engine(&paths, &asset, &Progress::default(), &no_cancel()).unwrap();
        assert_eq!(fs::read(paths.engine_dir.join(SERVER_EXE)).unwrap(), b"exe");
        assert!(!zip_path.exists());

        // A zip that does not match is fetched again (and fails here, with no server).
        fs::write(&zip_path, b"something else").unwrap();
        assert!(install_engine(&paths, &asset, &Progress::default(), &no_cancel()).is_err());
        assert_eq!(fs::read(paths.engine_dir.join(SERVER_EXE)).unwrap(), b"exe", "the engine is untouched");
    }

    /// update-release.4 / ui-docs.1: switching the build from Settings while the engine runs from `engine\` (its
    /// program and its working folder) works. The running files move aside, the new build moves in, and the old one
    /// goes once it has stopped.
    #[cfg(windows)]
    #[test]
    fn the_engine_is_replaced_while_it_runs() {
        use std::process::{Command, Stdio};

        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        paths.ensure().unwrap();
        // A stand-in for whisper-server.exe: a copy of cmd.exe that waits for input, with engine\ as working folder.
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("cmd.exe");
        let exe = paths.engine_dir.join(SERVER_EXE);
        fs::copy(&cmd, &exe).unwrap();
        fs::write(paths.engine_dir.join("VARIANT"), "cpu").unwrap();
        let mut running = Command::new(&exe)
            .args(["/d", "/q", "/k"])
            .current_dir(&paths.engine_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert!(fs::remove_file(&exe).is_err(), "a running program cannot be deleted");

        let (_srv, asset) = engine_asset(&[("Release/whisper-server.exe", b"new"), ("Release/ggml-cuda.dll", b"dll")]);
        let result = install_engine(&paths, &asset, &Progress::default(), &no_cancel());
        let old = sibling(&paths.engine_dir, OLD);
        let old_kept = old.join(SERVER_EXE).is_file();
        running.kill().unwrap();
        running.wait().unwrap();
        result.unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(engine_installed(&paths).map(|(_, v)| v), Some(EngineVariant::Cuda12));
        assert!(old_kept, "the running build waits aside");

        // Once it has stopped, the start (or the background retry) removes it.
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while old.exists() {
            assert!(std::time::Instant::now() < end, "{} was not removed", old.display());
            remove_leftovers(&paths);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// A file that cannot be moved (open without sharing) fails the install as "in use" and leaves the old engine
    /// whole, with nothing half moved.
    #[cfg(windows)]
    #[test]
    fn an_engine_that_cannot_be_moved_is_left_whole() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        paths.ensure().unwrap();
        fs::write(paths.engine_dir.join(SERVER_EXE), b"old").unwrap();
        fs::write(paths.engine_dir.join("VARIANT"), "cpu").unwrap();
        // Last in the folder's order, so the files before it are moved first and must come back.
        let locked = paths.engine_dir.join("zz-locked.dll");
        fs::write(&locked, b"dll").unwrap();
        let hold = fs::OpenOptions::new().read(true).share_mode(0).open(&locked).unwrap();

        let (_srv, asset) = engine_asset(&[("Release/whisper-server.exe", b"new")]);
        let err = install_engine(&paths, &asset, &Progress::default(), &no_cancel()).unwrap_err();
        drop(hold);
        assert!(format!("{err:#}").contains("still using it"), "{err:#}");
        assert_eq!(fs::read(paths.engine_dir.join(SERVER_EXE)).unwrap(), b"old");
        assert_eq!(fs::read_to_string(paths.engine_dir.join("VARIANT")).unwrap(), "cpu");
        assert!(locked.is_file());
        assert!(!sibling(&paths.engine_dir, OLD).exists() && !sibling(&paths.engine_dir, ".tmp").exists());
    }

    #[test]
    fn engine_zip_without_server_is_rejected_and_keeps_old_engine() {
        let zip = make_zip(&[("Release/ggml.dll", b"dll")]);
        let srv = TestServer::start(HashMap::from([("/e.zip".to_string(), zip)]), true);
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        paths.ensure().unwrap();
        fs::write(paths.engine_dir.join("whisper-server.exe"), b"old").unwrap();
        let asset = EngineAsset {
            variant: EngineVariant::Cpu,
            release_tag: "b1".into(),
            name: "e.zip".into(),
            url: srv.url("/e.zip"),
            size: 0,
            sha256: None,
        };
        assert!(install_engine(&paths, &asset, &Progress::default(), &no_cancel()).is_err());
        assert_eq!(fs::read(paths.engine_dir.join("whisper-server.exe")).unwrap(), b"old");
    }

    #[test]
    fn platform_tools_install_keeps_folder() {
        let zip = make_zip(&[("platform-tools/adb.exe", b"adb"), ("platform-tools/AdbWinApi.dll", b"dll")]);
        let srv = TestServer::start(HashMap::from([("/pt.zip".to_string(), zip)]), true);
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        assert!(adb_installed(&paths).is_none());
        let adb = install_platform_tools_from(&paths, &srv.url("/pt.zip"), &Progress::default(), &no_cancel()).unwrap();
        assert_eq!(adb, paths.tools_dir.join("platform-tools").join("adb.exe"));
        assert_eq!(adb_installed(&paths), Some(adb));
        assert!(paths.tools_dir.join("platform-tools").join("AdbWinApi.dll").is_file());
        // Reinstall over the top works.
        install_platform_tools_from(&paths, &srv.url("/pt.zip"), &Progress::default(), &no_cancel()).unwrap();
    }

    /// A model entry for `data`, with its real size and hash.
    fn fake_model(data: &[u8]) -> ModelInfo {
        let sha: &'static str = Box::leak(hex::encode(Sha256::digest(data)).into_boxed_str());
        ModelInfo { bytes: data.len() as u64, sha256: sha, ..catalog::model("base").unwrap() }
    }

    #[test]
    fn model_install_verifies_and_records_the_download() {
        let data = payload(200_000);
        let srv = TestServer::start(HashMap::from([("/m.bin".to_string(), data.clone())]), true);
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let m = fake_model(&data);
        assert_eq!(model_check(&paths, &m), ModelCheck::Missing);
        assert!(!model_installed(&paths, &m));
        let p = install_model_from(&paths, &m, &srv.url("/m.bin"), &Progress::default(), &no_cancel()).unwrap();
        assert_eq!(p, paths.models_dir.join("ggml-base-q5_1.bin"));
        assert_eq!(fs::read(&p).unwrap(), data);
        assert_eq!(model_check(&paths, &m), ModelCheck::Verified);
        assert!(model_installed(&paths, &m));
        let record = fs::read_to_string(paths.models_dir.join("ggml-base-q5_1.bin.ok")).unwrap();
        assert!(record.starts_with("size=200000\nmtime="), "{record}");

        // Installing again finds the verified file and downloads nothing.
        let requests = srv.ranges.lock().unwrap().len();
        install_model_from(&paths, &m, &srv.url("/m.bin"), &Progress::default(), &no_cancel()).unwrap();
        assert_eq!(srv.ranges.lock().unwrap().len(), requests);
    }

    #[test]
    fn a_model_that_fails_its_checksum_is_not_installed() {
        let data = payload(200_000);
        let srv =
            TestServer::start(HashMap::from([("/m.bin".to_string(), b"<html>captive portal</html>".to_vec())]), true);
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let m = fake_model(&data);
        let err = install_model_from(&paths, &m, &srv.url("/m.bin"), &Progress::default(), &no_cancel()).unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
        assert_eq!(model_check(&paths, &m), ModelCheck::Missing);
    }

    #[test]
    fn a_changed_or_wrong_sized_model_is_not_installed_and_an_old_unchecked_one_is_hashed_once() {
        let data = payload(50_000);
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        paths.ensure().unwrap();
        let m = fake_model(&data);
        let file = model_path(&paths, &m);

        // A right-sized file without a record (downloaded by 0.1) still counts, and hashing it once records it.
        fs::write(&file, &data).unwrap();
        assert_eq!(model_check(&paths, &m), ModelCheck::Unchecked);
        assert!(model_installed(&paths, &m));
        assert!(ensure_model_verified(&paths, &m).unwrap());
        assert_eq!(model_check(&paths, &m), ModelCheck::Verified);

        // The file changes after the check: its size or time no longer match the record.
        fs::write(&file, payload(50_001)).unwrap();
        assert_eq!(model_check(&paths, &m), ModelCheck::Changed);
        assert!(!model_installed(&paths, &m), "a re-download is offered");

        // Wrong size and no record: an HTML page or a cut-off file is not the model.
        fs::remove_file(paths.models_dir.join(format!("{}.ok", m.file))).unwrap();
        fs::write(&file, b"<html>").unwrap();
        assert_eq!(model_check(&paths, &m), ModelCheck::Changed);

        // Right size, wrong bytes: hashing finds it and removes the file.
        let mut wrong = data.clone();
        wrong[0] ^= 0xff;
        fs::write(&file, &wrong).unwrap();
        assert_eq!(model_check(&paths, &m), ModelCheck::Unchecked);
        assert!(!ensure_model_verified(&paths, &m).unwrap());
        assert_eq!(model_check(&paths, &m), ModelCheck::Missing);
    }

    #[test]
    fn zip_slip_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        for bad in ["../evil.txt", "Release/../../evil.txt", "/abs/evil.txt", "C:/evil.txt", "a\\..\\..\\evil.txt"] {
            let zip_path = root.path().join("bad.zip");
            fs::write(&zip_path, make_zip(&[("ok.txt", b"ok"), (bad, b"evil")])).unwrap();
            let target = root.path().join("target");
            let err = extract_zip(&zip_path, &target, Layout::Keep, &no_cancel()).unwrap_err();
            assert!(format!("{err:#}").contains("unsafe path"), "{bad}: {err:#}");
            assert!(!target.join("ok.txt").exists(), "{bad}: nothing may be written");
            assert!(!root.path().join("evil.txt").exists());
            let _ = fs::remove_dir_all(&target);
        }
    }

    #[test]
    fn flatten_without_release_folder_takes_everything() {
        let root = tempfile::tempdir().unwrap();
        let zip_path = root.path().join("z.zip");
        fs::write(&zip_path, make_zip(&[("a/one.dll", b"1"), ("two.dll", b"2")])).unwrap();
        let target = root.path().join("t");
        extract_zip(&zip_path, &target, Layout::Flatten { folder: "Release" }, &no_cancel()).unwrap();
        assert!(target.join("one.dll").is_file() && target.join("two.dll").is_file());
    }

    #[test]
    fn engine_installed_defaults_to_cpu_without_marker() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        paths.ensure().unwrap();
        fs::write(paths.engine_dir.join("whisper-server.exe"), b"x").unwrap();
        assert_eq!(engine_installed(&paths).unwrap().1, EngineVariant::Cpu);
    }
}
