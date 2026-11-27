//! What can be downloaded, from where.
//!
//! - Models: whisper.cpp ggml files from Hugging Face `ggerganov/whisper.cpp` (`resolve/main/<file>`), each with its
//!   exact size and SHA-256 (the Hugging Face LFS hash), checked after the download.
//! - Engine: the pinned `ggml-org/whisper.cpp` build [`ENGINE_TAG`] (asked through `/releases/tags/<tag>`); only when
//!   that tag is gone does the newest release with Windows assets stand in. Asset names changed over time
//!   (`whisper-cublas-12.4.0-bin-x64.zip` -> `whisper-bin-win-cuda-12.4.0-x64.zip`), so the fallback matches by
//!   pattern. The release API's `digest` field ("sha256:...") is used for verification.
//! - adb: Google's platform-tools zip (not redistributed with Muhatap).
//!
//! OWNER: setup agent.

use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::update::release::{CheckError, status_error};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: &'static str,
    pub file: &'static str,
    pub size_mb: u32,
    /// Exact size in bytes; a file of another size is not this model.
    pub bytes: u64,
    /// SHA-256 of the file (the Hugging Face LFS hash, lowercase hex), checked once after the download.
    pub sha256: &'static str,
    /// One-line description in English. The UI shows it through `ui::i18n::model_note`, which has the Turkish text.
    pub note: &'static str,
    /// Recommended for live use on CPU-only machines.
    pub cpu_friendly: bool,
}

impl ModelInfo {
    pub fn url(&self) -> String {
        format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}", self.file)
    }
}

/// Offered models, best first: large-v3-turbo (q5_0), small (q5_1), base (q5_1), medium (q5_0).
pub fn models() -> Vec<ModelInfo> {
    vec![
        ModelInfo {
            id: "large-v3-turbo",
            file: "ggml-large-v3-turbo-q5_0.bin",
            size_mb: 574,
            bytes: 574041195,
            sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
            note: "Best accuracy at a good speed; recommended with an NVIDIA GPU.",
            cpu_friendly: false,
        },
        ModelInfo {
            id: "small",
            file: "ggml-small-q5_1.bin",
            size_mb: 190,
            bytes: 190085487,
            sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
            note: "Good accuracy; fast enough for live use on a modern CPU.",
            cpu_friendly: true,
        },
        ModelInfo {
            id: "base",
            file: "ggml-base-q5_1.bin",
            size_mb: 60,
            bytes: 59707625,
            sha256: "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
            note: "Smallest and fastest; lower accuracy, fine for slow computers.",
            cpu_friendly: true,
        },
        ModelInfo {
            id: "medium",
            file: "ggml-medium-q5_0.bin",
            size_mb: 539,
            bytes: 539212467,
            sha256: "19fea4b380c3a618ec4723c3eef2eb785ffba0d0538cf43f8f235e7b3b34220f",
            note: "High accuracy but slow on CPU; mainly useful for post-call transcription.",
            cpu_friendly: false,
        },
    ]
}

pub fn model(id: &str) -> Option<ModelInfo> {
    models().into_iter().find(|m| m.id == id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineVariant {
    /// NVIDIA GPU, CUDA 12 build (large download, includes CUDA runtime DLLs).
    Cuda12,
    /// CPU build (small download).
    Cpu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineAsset {
    pub variant: EngineVariant,
    pub release_tag: String,
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

/// The whisper.cpp build Muhatap is tested with. The `v1.9.6` release itself carries no binaries; its Windows builds
/// are published on the build release `b5907` (commit 5eaee0cc, the parent of the v1.9.6 tag), so that is the tag
/// pinned here.
pub const ENGINE_TAG: &str = "b5907";

/// The pinned assets and their SHA-256 (from the release's `digest` fields), so a changed file is refused.
const PINNED_ASSETS: [(EngineVariant, &str, &str); 2] = [
    (
        EngineVariant::Cpu,
        "whisper-blas-bin-x64.zip",
        "98a4691eb23a3a2afe91b0773bea5b2b4bcd5e7432a49e588724e84268711f11",
    ),
    (
        EngineVariant::Cuda12,
        "whisper-bin-win-cuda-12.4.0-x64.zip",
        "34f872ce724ca1ff0a4afca481853e5ee74250f8cb22153e499f953562846039",
    ),
];

const RELEASES_API: &str = "https://api.github.com/repos/ggml-org/whisper.cpp/releases";

/// An answer of the GitHub API for the engine lookup.
#[derive(Debug)]
pub(crate) enum ApiAnswer {
    /// 2xx with its body.
    Json(String),
    /// 404: the release or tag does not exist (any more).
    Gone,
}

/// One anonymous GET against the API. A rate limit or another status becomes a [`CheckError`] in the error chain,
/// so the UI can name it ("GitHub request limit reached; try again after HH:MM").
fn api_get(url: &str) -> Result<ApiAnswer> {
    let agent = super::download::agent(Some(Duration::from_secs(60)));
    let mut resp = agent
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .call()
        .map_err(|e| CheckError::Network(e.to_string()))
        .with_context(|| format!("querying {url}"))?;
    let status = resp.status().as_u16();
    if status == 404 {
        return Ok(ApiAnswer::Gone);
    }
    if !(200..300).contains(&status) {
        return Err(anyhow::Error::new(status_error(status, resp.headers())).context(format!("querying {url}")));
    }
    let body = resp.body_mut().with_config().limit(16 * 1024 * 1024).read_to_string();
    Ok(ApiAnswer::Json(body.with_context(|| format!("reading the answer of {url}"))?))
}

/// The engine asset for `variant`: the pinned build [`ENGINE_TAG`], or the newest release with Windows assets when
/// that tag is gone.
pub fn engine_asset(variant: EngineVariant) -> Result<EngineAsset> {
    engine_asset_with(variant, &api_get)
}

/// Kept for callers of the earlier name; returns the pinned build like [`engine_asset`].
pub fn latest_engine_asset(variant: EngineVariant) -> Result<EngineAsset> {
    engine_asset(variant)
}

/// [`engine_asset`] with the HTTP call given (tests).
pub(crate) fn engine_asset_with(
    variant: EngineVariant,
    get: &dyn Fn(&str) -> Result<ApiAnswer>,
) -> Result<EngineAsset> {
    let pinned_url = format!("{RELEASES_API}/tags/{ENGINE_TAG}");
    match get(&pinned_url)? {
        ApiAnswer::Json(body) => {
            let mut asset = pick_engine_asset(&body, variant)
                .with_context(|| format!("the pinned whisper.cpp build {ENGINE_TAG} has no {variant:?} asset"))?;
            if let Some((_, name, sha)) = PINNED_ASSETS.iter().find(|(v, _, _)| *v == variant) {
                if asset.name != *name {
                    bail!("the pinned whisper.cpp build {ENGINE_TAG} offers {} instead of {name}", asset.name);
                }
                if asset.sha256.as_deref().is_some_and(|d| d != *sha) {
                    bail!("the SHA-256 of {name} in whisper.cpp {ENGINE_TAG} changed on GitHub; not installed");
                }
                asset.sha256 = Some((*sha).to_string());
            }
            Ok(asset)
        }
        ApiAnswer::Gone => {
            log::warn!("setup: whisper.cpp {ENGINE_TAG} is gone from GitHub; using the newest release instead");
            match get(&format!("{RELEASES_API}?per_page=10"))? {
                ApiAnswer::Json(body) => pick_engine_asset(&body, variant),
                ApiAnswer::Gone => bail!("the whisper.cpp releases were not found on GitHub"),
            }
        }
    }
}

/// Picks the asset for `variant` from a GitHub releases JSON array, or from one release object (the `/tags/<tag>`
/// answer). Unit-testable without network.
///
/// Releases are searched newest first; the first one with a matching asset wins (version tags such as `v1.9.6`
/// carry no assets and are skipped naturally).
pub fn pick_engine_asset(releases_json: &str, variant: EngineVariant) -> Result<EngineAsset> {
    let releases: Value = serde_json::from_str(releases_json).context("parsing the releases JSON")?;
    let releases = match releases {
        Value::Array(list) => list,
        one @ Value::Object(_) => vec![one],
        _ => bail!("the releases JSON is neither a list nor a release"),
    };
    for release in &releases {
        let tag = release["tag_name"].as_str().unwrap_or_default();
        let Some(assets) = release["assets"].as_array() else { continue };
        let named = |name: &str| assets.iter().find(|a| a["name"].as_str() == Some(name));
        let found = match variant {
            EngineVariant::Cpu => named("whisper-blas-bin-x64.zip").or_else(|| named("whisper-bin-x64.zip")),
            EngineVariant::Cuda12 => assets.iter().find(|a| is_cuda12_x64(a["name"].as_str().unwrap_or_default())),
        };
        let Some(asset) = found else { continue };
        let url = asset["browser_download_url"].as_str().context("asset has no browser_download_url")?;
        return Ok(EngineAsset {
            variant,
            release_tag: tag.to_string(),
            name: asset["name"].as_str().unwrap_or_default().to_string(),
            url: url.to_string(),
            size: asset["size"].as_u64().unwrap_or(0),
            sha256: asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(|h| h.to_ascii_lowercase()),
        });
    }
    bail!("no Windows x64 {variant:?} asset found in the whisper.cpp releases")
}

/// `whisper-bin-win-cuda-12.4.0-x64.zip` or the older `whisper-cublas-12.4.0-bin-x64.zip`.
fn is_cuda12_x64(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".zip")
        && n.contains("x64")
        && !n.contains("arm64")
        && (n.contains("cuda-12") || n.contains("cublas-12"))
}

pub const PLATFORM_TOOLS_URL: &str = "https://dl.google.com/android/repository/platform-tools-latest-windows.zip";

/// True when an NVIDIA driver is present (`nvidia-smi -L` lists a GPU). Hidden process, 5 s timeout.
pub fn has_nvidia_gpu() -> bool {
    let mut cmd = Command::new("nvidia-smi");
    cmd.arg("-L").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let Ok(mut child) = crate::hide_console(&mut cmd).spawn() else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return false;
                }
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = stdout.read_to_string(&mut out);
                }
                return out.lines().any(|l| l.starts_with("GPU "));
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/setup/releases.json");

    #[test]
    fn model_table() {
        let m = models();
        assert_eq!(m.iter().map(|m| m.id).collect::<Vec<_>>(), ["large-v3-turbo", "small", "base", "medium"]);
        assert_eq!(model("small").unwrap().size_mb, 190);
        assert!(model("nope").is_none());
        assert!(model("base").unwrap().url().ends_with("/resolve/main/ggml-base-q5_1.bin"));
        assert_eq!(m.iter().filter(|m| m.cpu_friendly).count(), 2);
        assert_eq!(model("large-v3-turbo").unwrap().bytes, 574_041_195);
        for m in &m {
            assert_eq!(m.sha256.len(), 64, "{}", m.id);
            assert!(m.sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{}", m.id);
            assert_eq!((m.bytes as f64 / 1e6).round() as u32, m.size_mb, "{}: size_mb follows the byte size", m.id);
        }
    }

    const PINNED: &str = include_str!("../../tests/fixtures/setup/release-b5907.json");

    /// A fake API: answers by URL and records what was asked.
    fn fake_api<'a>(
        answers: &'a [(&'a str, Option<&'a str>)],
        asked: &'a std::cell::RefCell<Vec<String>>,
    ) -> impl Fn(&str) -> Result<ApiAnswer> + 'a {
        move |url: &str| {
            asked.borrow_mut().push(url.to_string());
            let (_, body) = answers.iter().find(|(u, _)| url.ends_with(u)).expect("unexpected URL");
            Ok(body.map_or(ApiAnswer::Gone, |b| ApiAnswer::Json(b.to_string())))
        }
    }

    #[test]
    fn the_pinned_engine_build_is_used_with_its_known_hash() {
        let asked = std::cell::RefCell::new(Vec::new());
        let get = fake_api(&[("/releases/tags/b5907", Some(PINNED))], &asked);
        let cpu = engine_asset_with(EngineVariant::Cpu, &get).unwrap();
        assert_eq!((cpu.release_tag.as_str(), cpu.name.as_str()), ("b5907", "whisper-blas-bin-x64.zip"));
        assert_eq!(cpu.sha256.as_deref(), Some("98a4691eb23a3a2afe91b0773bea5b2b4bcd5e7432a49e588724e84268711f11"));
        let gpu = engine_asset_with(EngineVariant::Cuda12, &get).unwrap();
        assert_eq!(gpu.name, "whisper-bin-win-cuda-12.4.0-x64.zip");
        assert_eq!(gpu.sha256.as_deref(), Some("34f872ce724ca1ff0a4afca481853e5ee74250f8cb22153e499f953562846039"));
        assert!(gpu.url.starts_with("https://github.com/ggml-org/whisper.cpp/releases/download/b5907/"));
        assert_eq!(asked.borrow().len(), 2, "one request per lookup, no release list");
    }

    #[test]
    fn a_vanished_pin_falls_back_to_the_newest_release() {
        let asked = std::cell::RefCell::new(Vec::new());
        let get = fake_api(&[("/releases/tags/b5907", None), ("/releases?per_page=10", Some(FIXTURE))], &asked);
        let a = engine_asset_with(EngineVariant::Cpu, &get).unwrap();
        assert_eq!(a.release_tag, "b5907", "the newest release with Windows assets in the fixture");
        assert_eq!(asked.borrow().len(), 2);
    }

    #[test]
    fn a_pinned_file_whose_hash_changed_is_refused() {
        let tampered = PINNED.replace(
            "sha256:98a4691eb23a3a2afe91b0773bea5b2b4bcd5e7432a49e588724e84268711f11",
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        );
        assert_ne!(tampered, PINNED);
        let asked = std::cell::RefCell::new(Vec::new());
        let answers = [("/releases/tags/b5907", Some(tampered.as_str()))];
        let get = fake_api(&answers, &asked);
        let err = engine_asset_with(EngineVariant::Cpu, &get).unwrap_err();
        assert!(format!("{err:#}").contains("changed on GitHub"), "{err:#}");
    }

    #[test]
    fn github_rate_limits_and_missing_tags_are_told_apart() {
        let base = crate::setup::testutil::canned(
            "403 Forbidden",
            &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "1900000000")],
            r#"{"message":"API rate limit exceeded"}"#,
        );
        let err = api_get(&format!("{base}/repos/ggml-org/whisper.cpp/releases/tags/b5907")).unwrap_err();
        let limit = err.chain().find_map(|c| c.downcast_ref::<CheckError>());
        assert!(
            matches!(limit, Some(CheckError::RateLimited { until }) if until.timestamp() == 1_900_000_000),
            "{err:#}"
        );

        let gone = crate::setup::testutil::canned("404 Not Found", &[], r#"{"message":"Not Found"}"#);
        assert!(matches!(api_get(&format!("{gone}/x")).unwrap(), ApiAnswer::Gone));
        let ok = crate::setup::testutil::canned("200 OK", &[], "[]");
        assert!(matches!(api_get(&format!("{ok}/x")).unwrap(), ApiAnswer::Json(b) if b == "[]"));
    }

    #[test]
    fn a_single_release_object_is_read_like_a_list() {
        let a = pick_engine_asset(PINNED, EngineVariant::Cpu).unwrap();
        assert_eq!(a.release_tag, "b5907");
        assert!(pick_engine_asset("42", EngineVariant::Cpu).is_err());
    }

    #[test]
    fn picks_cpu_from_real_fixture() {
        let a = pick_engine_asset(FIXTURE, EngineVariant::Cpu).unwrap();
        assert_eq!(a.release_tag, "b5907");
        assert_eq!(a.name, "whisper-blas-bin-x64.zip");
        assert!(a.url.starts_with("https://github.com/ggml-org/whisper.cpp/releases/download/b5907/"));
        assert!(a.size > 1_000_000);
        assert_eq!(a.sha256.as_deref().map(str::len), Some(64));
    }

    #[test]
    fn picks_cuda12_from_real_fixture() {
        let a = pick_engine_asset(FIXTURE, EngineVariant::Cuda12).unwrap();
        assert_eq!(a.release_tag, "b5907");
        assert_eq!(a.name, "whisper-bin-win-cuda-12.4.0-x64.zip");
        assert_eq!(a.variant, EngineVariant::Cuda12);
    }

    #[test]
    fn old_naming_and_fallbacks() {
        let json = r#"[
          {"tag_name":"v1.0","assets":[]},
          {"tag_name":"b1","assets":[
            {"name":"whisper-cublas-11.8.0-bin-x64.zip","size":1,"browser_download_url":"https://x/11"},
            {"name":"whisper-cublas-12.4.0-bin-x64.zip","size":2,"browser_download_url":"https://x/12","digest":"sha256:ABCD"},
            {"name":"whisper-bin-win-cuda-12.4.0-arm64.zip","size":3,"browser_download_url":"https://x/arm"},
            {"name":"whisper-bin-x64.zip","size":4,"browser_download_url":"https://x/cpu"}]}]"#;
        let c = pick_engine_asset(json, EngineVariant::Cuda12).unwrap();
        assert_eq!((c.name.as_str(), c.sha256.as_deref()), ("whisper-cublas-12.4.0-bin-x64.zip", Some("abcd")));
        let cpu = pick_engine_asset(json, EngineVariant::Cpu).unwrap();
        assert_eq!(cpu.name, "whisper-bin-x64.zip");
        assert_eq!(cpu.sha256, None);
    }

    #[test]
    fn no_match_is_an_error() {
        assert!(pick_engine_asset(r#"[{"tag_name":"v1","assets":[]}]"#, EngineVariant::Cpu).is_err());
        assert!(pick_engine_asset("{}", EngineVariant::Cpu).is_err());
    }
}

#[cfg(test)]
mod live {
    #[test]
    #[ignore = "network"]
    fn live_latest() {
        let a = super::latest_engine_asset(super::EngineVariant::Cpu).unwrap();
        println!("{a:?}");
        println!("nvidia: {}", super::has_nvidia_gpu());
    }
}
