//! Installing a release: download the `.sha256` and the zip from the repository's public release-download address,
//! verify the zip, then swap `muhatap.exe` and `muhatap-cli.exe`. The running exe is renamed to `<name>.old` (Windows
//! allows renaming a running program, not overwriting it) and the new one takes its name. The `.old` files stay until
//! the new version has run for a while (see `update::after_start`), so a broken release can be rolled back.
//!
//! Besides the two exes only the documents in [`EXTRAS`] are refreshed from the zip, best effort. Nothing else in the
//! program folder is touched: `config.toml`, `engine\`, `models\`, `tools\`, `data\` and `logs\` stay as they are.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use super::release::{self, Asset, Candidate, CheckError, Source};
use crate::setup::download::{DownloadState, Progress};

/// The programs an update replaces. Every release zip carries both under these names (see `scripts/package.ps1`).
pub const EXES: [&str; 2] = ["muhatap.exe", "muhatap-cli.exe"];

/// Documents refreshed from the zip when it has them. A failure here is logged and never fails the update.
pub const EXTRAS: [&str; 8] = [
    "README.md",
    "README.tr.md",
    "LICENSE",
    "LICENSE.txt",
    "LICENSE.md",
    "THIRD-PARTY-NOTICES.md",
    "CHANGELOG.md",
    "config.example.toml",
];

/// Downloads, verifies and installs `cand` into `dir` (the folder holding `muhatap.exe`). `work` is a scratch folder
/// for the download; it is removed afterwards. On any error the installed exes are as they were.
pub fn install(source: &Source, cand: &Candidate, dir: &Path, work: &Path, progress: &Progress) -> Result<()> {
    if !writable(dir) {
        return Err(CheckError::ProtectedFolder).with_context(|| format!("cannot write in {}", dir.display()));
    }
    progress.set_state(DownloadState::Downloading);
    fs::create_dir_all(work).with_context(|| format!("creating {}", work.display()))?;
    let result = (|| {
        let sums = fetch_text(source, &cand.sha256)?;
        let expected = parse_sha256(&sums, &cand.zip.name)?;
        let zip = work.join(file_name(&cand.zip.name)?);
        let actual = fetch(source, &cand.zip, &zip, progress)?;
        progress.set_state(DownloadState::Verifying);
        if actual != expected {
            let _ = fs::remove_file(&zip);
            return Err(CheckError::ChecksumMismatch(cand.zip.name.clone()).into());
        }
        progress.set_state(DownloadState::Extracting);
        replace_exes(&zip, dir)
    })();
    let _ = fs::remove_dir_all(work);
    result
}

/// True when a file can be created (and removed again) in `dir`. A program folder under Program Files usually
/// fails this; the update is then offered for installing by hand instead of failing after the download.
pub fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".muhatap-write-test-{}", std::process::id()));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(e) => {
            log::info!("update: {} is not writable: {e}", dir.display());
            false
        }
    }
}

/// A plain file name for a download (asset names come from the network).
fn file_name(name: &str) -> Result<&str> {
    let ok = !name.is_empty() && !name.contains(['/', '\\', ':']) && name != "." && name != "..";
    if !ok {
        bail!("unexpected file name '{name}' in the release");
    }
    Ok(name)
}

/// The request for a release file. Only the repository's release-download addresses are asked; GitHub answers with
/// a redirect to its storage host, which the agent follows (HTTPS only in production). No credentials are sent.
fn asset_request(source: &Source, asset: &Asset, global: Option<Duration>) -> Result<ureq::http::Response<ureq::Body>> {
    if !source.owns(&asset.url) {
        bail!("{} is not a release file of {}/{}", asset.url, source.owner, source.repo);
    }
    let agent = release::agent(global, source.https_only());
    let resp = agent
        .get(&asset.url)
        .header("Accept", "application/octet-stream")
        .call()
        .map_err(|e| CheckError::Network(e.to_string()))
        .with_context(|| format!("downloading {}", asset.name))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        // A missing file is not a missing repository: keep the status for the message.
        let err = match release::status_error(status, resp.headers()) {
            CheckError::RepositoryNotFound => CheckError::Http(status),
            other => other,
        };
        return Err(anyhow::Error::new(err).context(format!("downloading {}", asset.name)));
    }
    Ok(resp)
}

/// A small text asset (the `.sha256` file).
fn fetch_text(source: &Source, asset: &Asset) -> Result<String> {
    let mut resp = asset_request(source, asset, Some(Duration::from_secs(60)))?;
    resp.body_mut().with_config().limit(64 * 1024).read_to_string().with_context(|| format!("reading {}", asset.name))
}

/// Streams an asset into `dest` and returns its SHA-256 (lowercase hex).
fn fetch(source: &Source, asset: &Asset, dest: &Path, progress: &Progress) -> Result<String> {
    let mut resp = asset_request(source, asset, None)?;
    let total = resp.body().content_length().filter(|n| *n > 0).unwrap_or(asset.size);
    progress.total.store(total, Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);
    let mut file = File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let mut reader = resp.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut done = 0u64;
    loop {
        let n = reader.read(&mut buf).with_context(|| format!("reading {} (after {done} bytes)", asset.name))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).with_context(|| format!("writing {}", dest.display()))?;
        done += n as u64;
        progress.done.store(done, Ordering::Relaxed);
    }
    file.flush()?;
    if total > 0 && done != total {
        bail!("the connection closed early: {done} of {total} bytes of {}", asset.name);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// The hash in a `.sha256` file: its first token, `<hex>` alone or `<hex>  <file name>` (sha256sum format, `*` for
/// binary mode). When a name is given it must be the zip's.
pub fn parse_sha256(text: &str, zip_name: &str) -> Result<String> {
    let text = text.trim_start_matches('\u{feff}');
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).context("the .sha256 file is empty")?;
    let mut parts = line.split_whitespace();
    let hash = parts.next().unwrap_or_default().to_ascii_lowercase();
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the .sha256 file holds no SHA-256");
    }
    if let Some(name) = parts.next() {
        let name = name.trim_start_matches('*');
        if !name.eq_ignore_ascii_case(zip_name) {
            bail!("the .sha256 file is for '{name}', not '{zip_name}'");
        }
    }
    Ok(hash)
}

/// The index of the file entry named `name` (case-insensitive), wherever it sits in the zip.
fn find_entry(archive: &mut zip::ZipArchive<File>, name: &str) -> Option<usize> {
    (0..archive.len()).find(|&i| {
        archive.by_index(i).is_ok_and(|e| {
            e.is_file() && e.name().rsplit(['/', '\\']).next().is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
    })
}

/// Takes `muhatap.exe` and `muhatap-cli.exe` out of `zip` (wherever they sit in it) and swaps them into `dir`, then
/// refreshes the [`EXTRAS`] the zip carries.
pub fn replace_exes(zip: &Path, dir: &Path) -> Result<()> {
    let file = File::open(zip).with_context(|| format!("opening {}", zip.display()))?;
    let mut archive = zip::ZipArchive::new(file).with_context(|| format!("reading zip {}", zip.display()))?;
    let mut staged = Vec::new();
    let result = (|| {
        for exe in EXES {
            let index = find_entry(&mut archive, exe).with_context(|| format!("{exe} is not in the zip"))?;
            let mut entry = archive.by_index(index)?;
            let new = with_suffix(dir, exe, ".new");
            staged.push(new.clone());
            let mut out = File::create(&new).with_context(|| format!("cannot write in {}", dir.display()))?;
            std::io::copy(&mut entry, &mut out).with_context(|| format!("extracting {exe}"))?;
            out.sync_all()?;
        }
        swap_in(dir)
    })();
    if result.is_err() {
        for f in &staged {
            let _ = fs::remove_file(f);
        }
        return result;
    }
    refresh_extras(&mut archive, dir);
    Ok(())
}

/// Replaces the documents of [`EXTRAS`] that the zip has. Best effort: a failure is logged and the update stands.
fn refresh_extras(archive: &mut zip::ZipArchive<File>, dir: &Path) {
    for name in EXTRAS {
        let Some(index) = find_entry(archive, name) else { continue };
        let target = dir.join(name);
        let new = with_suffix(dir, name, ".new");
        let written = (|| -> Result<()> {
            let mut entry = archive.by_index(index)?;
            let mut out = File::create(&new)?;
            std::io::copy(&mut entry, &mut out)?;
            out.sync_all()?;
            drop(out);
            fs::rename(&new, &target)?;
            Ok(())
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&new);
            log::warn!("update: {name} was not refreshed: {e:#}");
        }
    }
}

fn with_suffix(dir: &Path, exe: &str, suffix: &str) -> PathBuf {
    dir.join(format!("{exe}{suffix}"))
}

/// Moves every `<exe>.new` over `<exe>`, keeping the previous one as `<exe>.old`. All or nothing: a failure puts the
/// files that were already swapped back.
fn swap_in(dir: &Path) -> Result<()> {
    let mut done: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let undo = |done: &[(PathBuf, Option<PathBuf>)]| {
        for (target, old) in done.iter().rev() {
            if let Some(old) = old {
                let _ = fs::remove_file(target);
                let _ = fs::rename(old, target);
            }
        }
    };
    for exe in EXES {
        let target = dir.join(exe);
        let new = with_suffix(dir, exe, ".new");
        let old = if target.exists() {
            let old = free_name(dir, exe, "old");
            if let Err(e) = fs::rename(&target, &old) {
                undo(&done);
                return Err(e).with_context(|| format!("moving {} aside", target.display()));
            }
            Some(old)
        } else {
            None
        };
        if let Err(e) = fs::rename(&new, &target) {
            if let Some(old) = &old {
                let _ = fs::rename(old, &target);
            }
            undo(&done);
            return Err(e).with_context(|| format!("putting the new {exe} in place"));
        }
        done.push((target, old));
    }
    Ok(())
}

/// `<exe>.<kind>`, or `<exe>.<n>.<kind>` when an earlier one is still there and cannot be removed (its program still
/// runs).
fn free_name(dir: &Path, exe: &str, kind: &str) -> PathBuf {
    let plain = with_suffix(dir, exe, &format!(".{kind}"));
    if !plain.exists() || fs::remove_file(&plain).is_ok() {
        return plain;
    }
    (1..1000).map(|n| with_suffix(dir, exe, &format!(".{n}.{kind}"))).find(|p| !p.exists()).unwrap_or(plain)
}

/// The kept copy of the previous `exe`: `<exe>.old`, else the highest numbered `<exe>.<n>.old`.
fn previous_of(dir: &Path, exe: &str) -> Option<PathBuf> {
    let plain = with_suffix(dir, exe, ".old");
    if plain.is_file() {
        return Some(plain);
    }
    (1..1000).rev().map(|n| with_suffix(dir, exe, &format!(".{n}.old"))).find(|p| p.is_file())
}

/// The previous version is still there (`muhatap.exe.old`), so it can be put back.
pub fn has_previous(dir: &Path) -> bool {
    previous_of(dir, EXES[0]).is_some()
}

/// Puts the previous version back: each current exe becomes `<exe>.bad` and its `.old` copy takes its name again.
/// Works while either version runs (a running exe may be renamed). The `.bad` files go at the next clean start.
pub fn restore_previous(dir: &Path) -> Result<()> {
    if !has_previous(dir) {
        bail!("no previous version is kept in {}", dir.display());
    }
    for exe in EXES {
        let Some(old) = previous_of(dir, exe) else { continue };
        let target = dir.join(exe);
        if target.exists() {
            let bad = free_name(dir, exe, "bad");
            fs::rename(&target, &bad).with_context(|| format!("moving {} aside", target.display()))?;
        }
        fs::rename(&old, &target).with_context(|| format!("putting {} back", target.display()))?;
    }
    Ok(())
}

/// Deletes what an earlier update left in `dir`: `<exe>.old`, `<exe>.bad` (also numbered) and stray `.new` files.
/// Files still in use are left for the next start. Returns how many were removed.
pub fn cleanup(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let left_by_update = EXES.iter().any(|exe| {
            name.strip_prefix(exe).is_some_and(|rest| {
                rest == ".new" || (rest.starts_with('.') && (rest.ends_with(".old") || rest.ends_with(".bad")))
            })
        }) || EXTRAS.iter().any(|extra| name == format!("{}.new", extra.to_ascii_lowercase()));
        if !left_by_update || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) => log::info!("update: {} stays for now: {e}", entry.path().display()),
        }
    }
    removed
}

/// Test helpers shared with the worker tests in `update::tests`: a fake GitHub and a fake program folder.
#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    use super::super::release::{Found, check};
    use super::*;

    pub(crate) fn sha_hex(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    /// One canned answer: status, extra headers, body.
    #[derive(Clone)]
    pub(crate) struct Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    pub(crate) fn ok(body: impl Into<Vec<u8>>) -> Reply {
        Reply { status: 200, headers: Vec::new(), body: body.into() }
    }

    /// A request as the server saw it: path and lower-cased headers.
    #[derive(Debug, Clone)]
    pub(crate) struct Seen {
        path: String,
        headers: BTreeMap<String, String>,
    }

    /// A tiny HTTP server standing in for GitHub: path (without query) → reply, and a record of every request.
    pub(crate) struct FakeGitHub {
        pub(crate) base: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl FakeGitHub {
        /// `routes` gets the server's base address, so answers can point back at it.
        pub(crate) fn start(routes: impl FnOnce(&str) -> Vec<(String, Reply)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let routes: BTreeMap<String, Reply> = routes(&base).into_iter().collect();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = seen.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let _ = serve(stream, &routes, &log);
                }
            });
            Self { base, seen }
        }

        pub(crate) fn source(&self) -> Source {
            Source::local(&self.base)
        }

        pub(crate) fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    fn serve(mut stream: TcpStream, routes: &BTreeMap<String, Reply>, log: &Mutex<Vec<Seen>>) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut first = String::new();
        reader.read_line(&mut first)?;
        let target = first.split_whitespace().nth(1).unwrap_or("/").to_string();
        let path = target.split('?').next().unwrap_or("/").to_string();
        let mut headers = BTreeMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            let line = line.trim();
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        log.lock().unwrap().push(Seen { path: path.clone(), headers });
        let reply =
            routes.get(&path).cloned().unwrap_or(Reply { status: 404, headers: Vec::new(), body: b"{}".to_vec() });
        let mut head =
            format!("HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n", reply.status, reply.body.len());
        for (k, v) in &reply.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;
        stream.write_all(&reply.body)
    }

    /// A zip like `scripts\package.ps1` makes: both exes and the documents at the top level, plus a `config.toml`
    /// that must never reach the program folder.
    pub(crate) fn release_zip(exe: &[u8], cli: &[u8]) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut out);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, data) in [
                ("muhatap.exe", exe),
                ("muhatap-cli.exe", cli),
                ("README.md", b"new readme".as_slice()),
                ("LICENSE", b"GPL".as_slice()),
                ("THIRD-PARTY-NOTICES.md", b"notices".as_slice()),
                ("config.example.toml", b"# new example".as_slice()),
                ("config.toml", b"ui_language = \"en\"".as_slice()),
            ] {
                z.start_file(name, opts).unwrap();
                z.write_all(data).unwrap();
            }
            z.finish().unwrap();
        }
        out.into_inner()
    }

    pub(crate) const TAG: &str = "v0.2.0-beta.1";
    pub(crate) const ZIP: &str = "Muhatap-0.2.0-beta.1-windows-x64.zip";

    /// The release-download path of a file of [`TAG`] on the fake server.
    pub(crate) fn download_path(name: &str) -> String {
        format!("/o/r/releases/download/{TAG}/{name}")
    }

    /// The release list, with asset addresses on `base`.
    pub(crate) fn releases_json(base: &str) -> String {
        serde_json::json!([
            {"tag_name": "v0.1.0", "prerelease": false, "draft": false, "html_url": "x", "assets": []},
            {"tag_name": TAG, "prerelease": true, "draft": false, "html_url": format!("{base}/o/r/releases/tag/{TAG}"),
             "assets": [
                {"name": ZIP, "browser_download_url": format!("{base}{}", download_path(ZIP)), "size": 0},
                {"name": format!("{ZIP}.sha256"),
                 "browser_download_url": format!("{base}{}", download_path(&format!("{ZIP}.sha256"))), "size": 0}
             ]}
        ])
        .to_string()
    }

    /// GitHub's release-download answers: a redirect to the storage host (here the same server, another path).
    pub(crate) fn asset_routes(base: &str, zip: &[u8], sums: &str) -> Vec<(String, Reply)> {
        let redirect = |to: &str| Reply {
            status: 302,
            headers: vec![("Location".into(), format!("{base}{to}"))],
            body: Vec::new(),
        };
        vec![
            (download_path(ZIP), redirect("/storage/zip")),
            (download_path(&format!("{ZIP}.sha256")), redirect("/storage/sha")),
            ("/storage/zip".into(), ok(zip.to_vec())),
            ("/storage/sha".into(), ok(sums.as_bytes().to_vec())),
        ]
    }

    /// A fake install: the two exes, an old README plus every folder and file an update must leave alone.
    pub(crate) fn fake_install(dir: &Path) {
        fs::write(dir.join("muhatap.exe"), b"old app").unwrap();
        fs::write(dir.join("muhatap-cli.exe"), b"old cli").unwrap();
        fs::write(dir.join("README.md"), b"old readme").unwrap();
        fs::write(dir.join("config.toml"), "ui_language = \"tr\"\n").unwrap();
        for (sub, file) in [
            ("engine", "whisper-server.exe"),
            ("models", "ggml-large-v3-turbo.bin"),
            ("tools", "adb.exe"),
            ("data", "contacts.csv"),
            ("logs", "muhatap.log"),
        ] {
            fs::create_dir_all(dir.join(sub)).unwrap();
            fs::write(dir.join(sub).join(file), format!("{sub} content")).unwrap();
        }
    }

    /// Every file under `dir` except the exes, the refreshed documents and what the swap leaves next to them, with
    /// its SHA-256.
    pub(crate) fn untouched(dir: &Path) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                    continue;
                }
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                if EXES.iter().chain(EXTRAS.iter()).any(|x| rel.starts_with(x)) {
                    continue;
                }
                out.insert(rel, sha_hex(&fs::read(&p).unwrap()));
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    #[test]
    fn sha_files_parse_in_both_shapes() {
        let h = "AB".repeat(32);
        assert_eq!(parse_sha256(&h, ZIP).unwrap(), "ab".repeat(32));
        assert_eq!(parse_sha256(&format!("\u{feff}{h}  {ZIP}\r\n"), ZIP).unwrap(), "ab".repeat(32));
        assert_eq!(parse_sha256(&format!("{h} *{ZIP}"), ZIP).unwrap(), "ab".repeat(32));
        assert_eq!(parse_sha256(&format!("\n\n{h}  {ZIP}\nsecond line"), ZIP).unwrap(), "ab".repeat(32));
        assert!(parse_sha256(&format!("{h}  other.zip"), ZIP).is_err());
        assert!(parse_sha256("1234  x.zip", ZIP).is_err());
        assert!(parse_sha256(&format!("{}  {ZIP}", "g".repeat(64)), ZIP).is_err());
        assert!(parse_sha256("  \n", ZIP).is_err());
    }

    #[test]
    fn the_check_sends_no_token_and_finds_the_beta() {
        let gh = FakeGitHub::start(|base| vec![("/repos/o/r/releases".into(), ok(releases_json(base)))]);
        let v010 = semver::Version::new(0, 1, 0);
        let Found::Newer(c) = check(&gh.source(), &v010, true).unwrap() else { panic!("expected the beta") };
        assert_eq!(c.tag, TAG);
        // Without betas nothing counts: v0.1.0 in this list has no files.
        assert_eq!(check(&gh.source(), &v010, false).unwrap(), Found::UpToDate { latest: None });
        let seen = gh.seen();
        let req = &seen[0];
        assert_eq!(req.path, "/repos/o/r/releases");
        assert!(!req.headers.contains_key("authorization"), "no credentials are ever sent");
        assert_eq!(req.headers.get("accept").map(String::as_str), Some("application/vnd.github+json"));
        let agent = req.headers.get("user-agent").cloned().unwrap_or_default();
        assert_eq!(agent, format!("Muhatap/{}", env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn assets_outside_the_repository_are_refused() {
        // The list names files on another server: the check refuses the release and asks that server nothing.
        let other = FakeGitHub::start(|_| Vec::new());
        let json = releases_json(&other.base);
        let gh = FakeGitHub::start(move |_| vec![("/repos/o/r/releases".into(), ok(json))]);
        let err = check(&gh.source(), &semver::Version::new(0, 1, 0), true).unwrap_err();
        assert!(matches!(err, CheckError::BadAnswer(_)), "{err}");
        assert!(other.seen().is_empty());
    }

    #[test]
    fn limits_missing_repositories_and_dead_servers_say_so() {
        let limited = Reply {
            status: 403,
            headers: vec![
                ("x-ratelimit-remaining".into(), "0".into()),
                ("x-ratelimit-reset".into(), "1900000000".into()),
            ],
            body: br#"{"message":"API rate limit exceeded"}"#.to_vec(),
        };
        let gh = FakeGitHub::start(move |_| vec![("/repos/o/r/releases".into(), limited)]);
        let cur = semver::Version::new(0, 1, 0);
        let err = check(&gh.source(), &cur, true).unwrap_err();
        assert!(matches!(&err, CheckError::RateLimited { until } if until.timestamp() == 1_900_000_000), "{err:?}");
        // No route: the repository is gone.
        let gh = FakeGitHub::start(|_| Vec::new());
        assert_eq!(check(&gh.source(), &cur, true), Err(CheckError::RepositoryNotFound));
        // Nothing listening.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let dead = Source::local(&format!("http://127.0.0.1:{port}"));
        assert!(matches!(check(&dead, &cur, true), Err(CheckError::Network(_))));
        // Not JSON.
        let gh = FakeGitHub::start(|_| vec![("/repos/o/r/releases".into(), ok("<html>"))]);
        assert!(matches!(check(&gh.source(), &cur, true), Err(CheckError::BadAnswer(_))));
    }

    /// Runs a whole install against the fake server into a fake program folder.
    fn run_install(zip: &[u8], sums: &str) -> (tempfile::TempDir, Result<()>, Vec<Seen>, BTreeMap<String, String>) {
        let (zip_bytes, sums) = (zip.to_vec(), sums.to_string());
        let gh = FakeGitHub::start(move |base| asset_routes(base, &zip_bytes, &sums));
        let releases: Vec<release::GhRelease> = serde_json::from_str(&releases_json(&gh.base)).unwrap();
        let Found::Newer(cand) = release::pick(&releases, &semver::Version::new(0, 1, 0), true) else { panic!() };
        let dir = tempfile::tempdir().unwrap();
        let inst = dir.path().join("Muhatap");
        fs::create_dir_all(&inst).unwrap();
        fake_install(&inst);
        let before = untouched(&inst);
        let work = dir.path().join("work");
        let result = install(&gh.source(), &cand, &inst, &work, &Progress::default());
        assert!(!work.exists(), "the scratch folder is removed");
        (dir, result, gh.seen(), before)
    }

    #[test]
    fn install_swaps_the_exes_refreshes_the_documents_and_keeps_old_exes() {
        let zip = release_zip(b"new app", b"new cli");
        let sums = format!("{}  {ZIP}\n", sha_hex(&zip));
        let (dir, result, seen, before) = run_install(&zip, &sums);
        result.unwrap();
        let d = &dir.path().join("Muhatap");
        assert_eq!(fs::read(d.join("muhatap.exe")).unwrap(), b"new app");
        assert_eq!(fs::read(d.join("muhatap-cli.exe")).unwrap(), b"new cli");
        assert_eq!(fs::read(d.join("muhatap.exe.old")).unwrap(), b"old app");
        assert_eq!(fs::read(d.join("muhatap-cli.exe.old")).unwrap(), b"old cli");
        assert_eq!(fs::read(d.join("README.md")).unwrap(), b"new readme");
        assert_eq!(fs::read(d.join("LICENSE")).unwrap(), b"GPL");
        assert_eq!(fs::read(d.join("THIRD-PARTY-NOTICES.md")).unwrap(), b"notices");
        assert_eq!(fs::read(d.join("config.example.toml")).unwrap(), b"# new example");
        assert_eq!(fs::read_to_string(d.join("config.toml")).unwrap(), "ui_language = \"tr\"\n", "config stays");
        assert_eq!(untouched(d), before, "config, engine, models, tools, data and logs stay as they were");

        // Both files come from the release-download addresses, which redirect to storage; nothing carries a token.
        let downloads = seen.iter().filter(|s| s.path.starts_with("/o/r/releases/download/")).count();
        let storage = seen.iter().filter(|s| s.path.starts_with("/storage/")).count();
        assert_eq!((downloads, storage), (2, 2));
        assert!(seen.iter().all(|s| !s.headers.contains_key("authorization")));

        // Cleaning up removes the .old files and nothing else.
        assert_eq!(cleanup(d), 2);
        assert!(!d.join("muhatap.exe.old").exists() && !d.join("muhatap-cli.exe.old").exists());
        assert_eq!(fs::read(d.join("muhatap.exe")).unwrap(), b"new app");
        assert_eq!(untouched(d), before);
    }

    #[test]
    fn a_wrong_checksum_installs_nothing() {
        let zip = release_zip(b"new app", b"new cli");
        let sums = format!("{}  {ZIP}\n", sha_hex(b"something else"));
        let (dir, result, _, before) = run_install(&zip, &sums);
        let err = result.unwrap_err();
        assert!(err.chain().any(|c| matches!(c.downcast_ref(), Some(CheckError::ChecksumMismatch(_)))), "{err:#}");
        let d = &dir.path().join("Muhatap");
        assert_eq!(fs::read(d.join("muhatap.exe")).unwrap(), b"old app");
        assert_eq!(fs::read(d.join("muhatap-cli.exe")).unwrap(), b"old cli");
        assert_eq!(fs::read(d.join("README.md")).unwrap(), b"old readme");
        assert!(!d.join("muhatap.exe.old").exists() && !d.join("muhatap.exe.new").exists());
        assert_eq!(untouched(d), before);
    }

    #[test]
    fn a_zip_without_both_exes_installs_nothing() {
        let mut out = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut out);
            z.start_file("Muhatap/muhatap.exe", zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(b"new app").unwrap();
            z.start_file("Muhatap/README.md", zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(b"new readme").unwrap();
            z.finish().unwrap();
        }
        let zip = out.into_inner();
        let sums = format!("{}  {ZIP}\n", sha_hex(&zip));
        let (dir, result, _, _) = run_install(&zip, &sums);
        assert!(format!("{:#}", result.unwrap_err()).contains("muhatap-cli.exe is not in the zip"));
        let d = &dir.path().join("Muhatap");
        assert_eq!(fs::read(d.join("muhatap.exe")).unwrap(), b"old app");
        assert_eq!(fs::read(d.join("README.md")).unwrap(), b"old readme", "documents change only with the exes");
        assert!(!d.join("muhatap.exe.new").exists(), "the staged copy is removed");
    }

    #[test]
    fn exes_in_a_subfolder_of_the_zip_are_found() {
        let mut out = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut out);
            for (n, d) in [("Muhatap-0.2.0/muhatap.exe", b"A".as_slice()), ("Muhatap-0.2.0/MUHATAP-CLI.EXE", b"B")] {
                z.start_file(n, zip::write::SimpleFileOptions::default()).unwrap();
                z.write_all(d).unwrap();
            }
            z.finish().unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("u.zip");
        fs::write(&zip, out.into_inner()).unwrap();
        let inst = dir.path().join("inst");
        fs::create_dir_all(&inst).unwrap();
        replace_exes(&zip, &inst).unwrap();
        assert_eq!(fs::read(inst.join("muhatap.exe")).unwrap(), b"A");
        assert_eq!(fs::read(inst.join("muhatap-cli.exe")).unwrap(), b"B");
        assert!(!inst.join("muhatap.exe.old").exists(), "nothing to keep on a fresh folder");
        assert!(!has_previous(&inst));
    }

    #[test]
    fn a_stuck_old_file_gets_a_numbered_name_and_cleanup_takes_only_update_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // A directory cannot be removed with remove_file: it stands in for an .old still in use.
        fs::create_dir_all(d.join("muhatap.exe.old")).unwrap();
        assert_eq!(free_name(d, "muhatap.exe", "old"), d.join("muhatap.exe.1.old"));
        fs::write(d.join("muhatap.exe.old2"), b"").unwrap();
        fs::write(d.join("muhatap.exe.3.old"), b"").unwrap();
        fs::write(d.join("muhatap.exe.bad"), b"").unwrap();
        fs::write(d.join("muhatap-cli.exe.new"), b"").unwrap();
        fs::write(d.join("README.md.new"), b"").unwrap();
        fs::write(d.join("notes.old"), b"").unwrap();
        fs::write(d.join("config.toml.bad"), b"").unwrap();
        assert_eq!(cleanup(d), 4, "the numbered .old, the .bad and both stray .new files");
        assert!(
            d.join("muhatap.exe.old2").exists() && d.join("notes.old").exists() && d.join("config.toml.bad").exists()
        );
    }

    #[test]
    fn the_previous_version_can_be_put_back_and_the_bad_one_goes_at_cleanup() {
        let zip = release_zip(b"new app", b"new cli");
        let sums = format!("{}  {ZIP}\n", sha_hex(&zip));
        let (dir, result, _, before) = run_install(&zip, &sums);
        result.unwrap();
        let d = &dir.path().join("Muhatap");
        assert!(has_previous(d));
        restore_previous(d).unwrap();
        assert_eq!(fs::read(d.join("muhatap.exe")).unwrap(), b"old app");
        assert_eq!(fs::read(d.join("muhatap-cli.exe")).unwrap(), b"old cli");
        assert_eq!(fs::read(d.join("muhatap.exe.bad")).unwrap(), b"new app");
        assert!(!has_previous(d));
        assert!(restore_previous(d).is_err(), "nothing left to put back");
        assert_eq!(cleanup(d), 2);
        assert_eq!(untouched(d), before);
    }

    #[test]
    fn a_numbered_old_copy_is_found_when_the_plain_one_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::write(d.join("muhatap.exe"), b"new").unwrap();
        fs::write(d.join("muhatap.exe.1.old"), b"older").unwrap();
        fs::write(d.join("muhatap.exe.2.old"), b"old").unwrap();
        assert!(has_previous(d));
        restore_previous(d).unwrap();
        assert_eq!(fs::read(d.join("muhatap.exe")).unwrap(), b"old");
        assert_eq!(fs::read(d.join("muhatap.exe.bad")).unwrap(), b"new");
    }

    #[test]
    fn a_protected_folder_is_found_before_anything_is_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        assert!(writable(dir.path()));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0, "the probe file is removed");
        let missing = dir.path().join("not-there");
        assert!(!writable(&missing));

        let gh = FakeGitHub::start(|_| Vec::new());
        let releases: Vec<release::GhRelease> = serde_json::from_str(&releases_json(&gh.base)).unwrap();
        let Found::Newer(cand) = release::pick(&releases, &semver::Version::new(0, 1, 0), true) else { panic!() };
        let err = install(&gh.source(), &cand, &missing, &dir.path().join("work"), &Progress::default()).unwrap_err();
        assert!(err.chain().any(|c| matches!(c.downcast_ref(), Some(CheckError::ProtectedFolder))), "{err:#}");
        assert!(gh.seen().is_empty(), "nothing was downloaded");
    }

    #[test]
    fn asset_names_from_the_network_stay_plain() {
        assert!(file_name("Muhatap-0.2.0-windows-x64.zip").is_ok());
        for bad in ["", "..", "../x.zip", "a\\b.zip", "C:x.zip"] {
            assert!(file_name(bad).is_err(), "{bad}");
        }
    }
}
