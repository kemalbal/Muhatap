//! Asking GitHub for the public releases of the repository and choosing the newest complete Windows package.
//!
//! The release list is one anonymous REST call (`GET /repos/{owner}/{repo}/releases`); no token is ever sent, so a
//! revoked or stale credential cannot break updates. The files themselves come from the release-download address
//! (`https://github.com/{owner}/{repo}/releases/download/...`), which is not an API call and does not count against
//! the 60 requests per hour GitHub allows an address without a token.

use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Local, TimeZone};
use semver::Version;
use serde::Deserialize;

/// One release as the GitHub REST API returns it (only the fields used).
#[derive(Debug, Clone, Deserialize)]
pub struct GhRelease {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<GhAsset>,
}

/// One file of a release. `browser_download_url` is the public address the updater downloads from.
#[derive(Debug, Clone, Deserialize)]
pub struct GhAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

/// A downloadable file of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

/// A release newer than the running one, with the files needed to install it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub version: Version,
    pub tag: String,
    /// Marked as a pre-release on GitHub or carrying a pre-release semver component (`-beta.1`).
    pub beta: bool,
    /// The release page, for the notes and for installing by hand.
    pub page: String,
    pub zip: Asset,
    pub sha256: Asset,
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Nothing newer. `latest` is the newest complete release counted by the current beta setting.
    UpToDate {
        latest: Option<Version>,
    },
    Newer(Candidate),
}

/// Why a check or an install failed. The technical detail goes to the log; the UI maps each variant to plain
/// language.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckError {
    /// GitHub's request limit for this address is used up (403/429 with `x-ratelimit-remaining: 0` or
    /// `retry-after`). The automatic check waits until `until`.
    #[error("GitHub request limit reached until {until}")]
    RateLimited { until: DateTime<Local> },
    /// The release list answered 404: the repository was renamed, deleted or made private.
    #[error("the GitHub repository was not found")]
    RepositoryNotFound,
    #[error("GitHub could not be reached: {0}")]
    Network(String),
    #[error("GitHub answered HTTP {0}")]
    Http(u16),
    #[error("GitHub's answer could not be read: {0}")]
    BadAnswer(String),
    /// While installing: the downloaded zip does not match its `.sha256`, so nothing was installed.
    #[error("SHA-256 of {0} does not match its .sha256 file; nothing was installed")]
    ChecksumMismatch(String),
    /// The program folder cannot be written (for example under Program Files), so the update cannot be installed
    /// from inside Muhatap.
    #[error("the program folder is not writable")]
    ProtectedFolder,
}

/// Where to ask. Tests point both origins at a local server.
#[derive(Debug, Clone)]
pub struct Source {
    /// `https://api.github.com` (no trailing slash).
    pub api: String,
    /// `https://github.com` (no trailing slash): the origin of the release-download addresses.
    pub downloads: String,
    pub owner: String,
    pub repo: String,
}

impl Source {
    pub fn github() -> Self {
        let (owner, repo) = super::repository();
        Self {
            api: "https://api.github.com".into(),
            downloads: "https://github.com".into(),
            owner: owner.into(),
            repo: repo.into(),
        }
    }

    /// Both origins on one local test server, repository `o/r`.
    #[cfg(test)]
    pub(crate) fn local(base: &str) -> Self {
        Self { api: base.into(), downloads: base.into(), owner: "o".into(), repo: "r".into() }
    }

    pub fn releases_url(&self) -> String {
        format!("{}/repos/{}/{}/releases?per_page=30", self.api, self.owner, self.repo)
    }

    /// `https://github.com/<owner>/<repo>/releases/download/`.
    pub fn download_prefix(&self) -> String {
        format!("{}/{}/{}/releases/download/", self.downloads, self.owner, self.repo)
    }

    /// Only this repository's release-download addresses may start a download. Where GitHub then redirects (its
    /// storage hosts change over time) is not pinned; the zip is verified against its `.sha256` instead.
    pub fn owns(&self, url: &str) -> bool {
        url.strip_prefix(&self.download_prefix()).is_some_and(|rest| !rest.is_empty())
    }

    /// Production sources are HTTPS only, redirects included; the local test server is plain HTTP.
    pub(crate) fn https_only(&self) -> bool {
        self.api.starts_with("https://") && self.downloads.starts_with("https://")
    }
}

/// The HTTP agent for the release list and the release files. Statuses are mapped by hand, and with `https_only`
/// a redirect to plain HTTP is an error.
pub(crate) fn agent(global: Option<Duration>, https_only: bool) -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(crate::setup::download::user_agent())
        .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_send_request(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_global(global)
        .http_status_as_error(false)
        .max_redirects(5)
        .https_only(https_only)
        .build()
        .into()
}

fn header<'a>(headers: &'a ureq::http::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim)
}

/// When GitHub accepts requests again: the later of `x-ratelimit-reset` (Unix seconds) and `retry-after` (seconds
/// or an HTTP date); an hour from now when neither can be read.
fn limited_until(headers: &ureq::http::HeaderMap, now: DateTime<Local>) -> DateTime<Local> {
    let reset = header(headers, "x-ratelimit-reset")
        .and_then(|v| v.parse::<i64>().ok())
        .and_then(|seconds| Local.timestamp_opt(seconds, 0).single());
    let retry = header(headers, "retry-after").and_then(|value| {
        value
            .parse::<i64>()
            .ok()
            .map(|seconds| now + ChronoDuration::seconds(seconds.max(0)))
            .or_else(|| DateTime::parse_from_rfc2822(value).ok().map(|d| d.with_timezone(&Local)))
    });
    [reset, retry].into_iter().flatten().max().unwrap_or(now + ChronoDuration::hours(1))
}

/// Maps a non-2xx GitHub answer. `now` is passed in so the rate-limit tests do not depend on the clock.
pub(crate) fn status_error_at(status: u16, headers: &ureq::http::HeaderMap, now: DateTime<Local>) -> CheckError {
    let remaining = header(headers, "x-ratelimit-remaining");
    let has_retry = header(headers, "retry-after").is_some();
    match status {
        403 | 429 if remaining == Some("0") || has_retry => {
            CheckError::RateLimited { until: limited_until(headers, now) }
        }
        404 => CheckError::RepositoryNotFound,
        code => CheckError::Http(code),
    }
}

pub(crate) fn status_error(status: u16, headers: &ureq::http::HeaderMap) -> CheckError {
    status_error_at(status, headers, Local::now())
}

/// Fetches the public release list (no `Authorization` header) and picks the update for `current`.
pub fn check(source: &Source, current: &Version, beta: bool) -> Result<Found, CheckError> {
    let agent = agent(Some(Duration::from_secs(60)), source.https_only());
    let mut resp = agent
        .get(source.releases_url())
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .call()
        .map_err(|e| CheckError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(status_error(status, resp.headers()));
    }
    let releases: Vec<GhRelease> = resp
        .body_mut()
        .with_config()
        .limit(8 * 1024 * 1024)
        .read_json()
        .map_err(|e| CheckError::BadAnswer(e.to_string()))?;
    let found = pick(&releases, current, beta);
    if let Found::Newer(candidate) = &found
        && !(source.owns(&candidate.zip.url) && source.owns(&candidate.sha256.url))
    {
        return Err(CheckError::BadAnswer(format!(
            "an asset of {} is outside {}",
            candidate.tag,
            source.download_prefix()
        )));
    }
    Ok(found)
}

/// `v0.2.0-beta.1` -> `0.2.0-beta.1`. Returns `None` for tags that are not versions.
pub fn parse_tag(tag: &str) -> Option<Version> {
    let tag = tag.trim();
    Version::parse(tag.strip_prefix(['v', 'V']).unwrap_or(tag)).ok()
}

/// The running version (from `Cargo.toml`).
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo.toml has a semver version")
}

/// The newest complete release above `current`. Drafts and non-version tags are skipped, betas count only with
/// `beta`, and a release without its zip and `.sha256` (a packaging mistake, an upload still running) is passed over
/// with a log line, so the next complete one can still be offered.
pub fn pick(releases: &[GhRelease], current: &Version, beta: bool) -> Found {
    let mut best: Option<(Version, &GhRelease, Asset, Asset)> = None;
    for release in releases.iter().filter(|release| !release.draft) {
        let Some(version) = parse_tag(&release.tag_name) else {
            log::debug!("update: tag '{}' is not a version; skipped", release.tag_name);
            continue;
        };
        if (release.prerelease || !version.pre.is_empty()) && !beta {
            continue;
        }
        let Some((zip, sha256)) = pick_assets(&release.assets, &version) else {
            log::warn!("update: release {} has no Windows zip with its .sha256; skipped", release.tag_name);
            continue;
        };
        if best.as_ref().is_none_or(|(best, ..)| version > *best) {
            best = Some((version, release, zip, sha256));
        }
    }
    let Some((version, release, zip, sha256)) = best else {
        return Found::UpToDate { latest: None };
    };
    if version <= *current {
        return Found::UpToDate { latest: Some(version) };
    }
    Found::Newer(Candidate {
        beta: release.prerelease || !version.pre.is_empty(),
        version,
        tag: release.tag_name.clone(),
        page: release.html_url.clone(),
        zip,
        sha256,
    })
}

/// The exact `Muhatap-<version>-windows-x64.zip` and `Muhatap-<version>-windows-x64.zip.sha256` pair.
pub fn pick_assets(assets: &[GhAsset], version: &Version) -> Option<(Asset, Asset)> {
    let zip_name = format!("Muhatap-{version}-windows-x64.zip");
    let sum_name = format!("{zip_name}.sha256");
    let zip = assets.iter().find(|asset| asset.name.eq_ignore_ascii_case(&zip_name))?;
    let sum = assets.iter().find(|asset| asset.name.eq_ignore_ascii_case(&sum_name))?;
    let convert =
        |asset: &GhAsset| Asset { name: asset.name.clone(), url: asset.browser_download_url.clone(), size: asset.size };
    Some((convert(zip), convert(sum)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/update/releases.json");

    fn version(value: &str) -> Version {
        Version::parse(value).unwrap()
    }

    fn fixture() -> Vec<GhRelease> {
        serde_json::from_str(FIXTURE).unwrap()
    }

    #[test]
    fn semver_orders_betas_before_the_final_release() {
        assert!(version("0.2.0-beta.1") < version("0.2.0-beta.2"));
        assert!(version("0.2.0-beta.2") < version("0.2.0"));
        assert!(version("0.2.0-beta.10") > version("0.2.0-beta.2"), "numeric parts compare as numbers");
        assert!(version("0.1.0") < version("0.2.0-beta.1"));
    }

    #[test]
    fn the_newest_installable_release_wins_and_an_incomplete_one_is_skipped() {
        // v0.3.0 is newer but has no .sha256, and the draft v0.4.0 never counts.
        let Found::Newer(candidate) = pick(&fixture(), &version("0.1.0"), true) else { panic!("expected an update") };
        assert_eq!(candidate.version, version("0.2.0-beta.2"));
        assert_eq!(candidate.tag, "v0.2.0-beta.2");
        assert!(candidate.beta);
        assert_eq!(candidate.zip.name, "Muhatap-0.2.0-beta.2-windows-x64.zip");
        assert_eq!(candidate.sha256.name, "Muhatap-0.2.0-beta.2-windows-x64.zip.sha256");
        assert!(candidate.zip.url.starts_with("https://github.com/kemalbal/Muhatap/releases/download/v0.2.0-beta.2/"));
        assert!(Source::github().owns(&candidate.zip.url) && Source::github().owns(&candidate.sha256.url));
    }

    #[test]
    fn prereleases_count_only_when_the_switch_is_on() {
        let releases = fixture();
        assert_eq!(pick(&releases, &version("0.1.0"), false), Found::UpToDate { latest: Some(version("0.1.0")) });
        assert!(matches!(pick(&releases, &version("0.1.0"), true), Found::Newer(_)));
        // A tag with a pre-release part counts as a beta even when GitHub does not mark it so.
        let unmarked: Vec<GhRelease> = serde_json::from_str(
            r#"[{"tag_name": "v0.5.0-rc.1", "assets": [
                {"name": "Muhatap-0.5.0-rc.1-windows-x64.zip", "browser_download_url": "x"},
                {"name": "Muhatap-0.5.0-rc.1-windows-x64.zip.sha256", "browser_download_url": "y"}]}]"#,
        )
        .unwrap();
        assert_eq!(pick(&unmarked, &version("0.1.0"), false), Found::UpToDate { latest: None });
    }

    #[test]
    fn nothing_newer_reports_the_newest_counted_release() {
        let releases = fixture();
        assert_eq!(
            pick(&releases, &version("0.2.0-beta.2"), true),
            Found::UpToDate { latest: Some(version("0.2.0-beta.2")) }
        );
        assert_eq!(pick(&[], &version("0.1.0"), true), Found::UpToDate { latest: None });
    }

    #[test]
    fn release_download_urls_must_belong_to_the_repository() {
        let source = Source::github();
        assert!(
            source.owns("https://github.com/kemalbal/Muhatap/releases/download/v0.2.0/Muhatap-0.2.0-windows-x64.zip")
        );
        assert!(!source.owns("https://github.com/kemalbal/Muhatap/releases/download/"));
        assert!(!source.owns("https://github.com/kemalbal/Muhatap-fork/releases/download/v1/x.zip"));
        assert!(!source.owns("https://github.com/someone/Muhatap/releases/download/v1/x.zip"));
        assert!(!source.owns("https://github.com.evil.example/kemalbal/Muhatap/releases/download/v1/x.zip"));
        assert!(!source.owns("http://github.com/kemalbal/Muhatap/releases/download/v1/x.zip"));
        assert!(!source.owns("https://api.github.com/repos/kemalbal/Muhatap/releases/assets/1"));
        assert!(source.https_only());
        assert!(!Source::local("http://127.0.0.1:9").https_only());
    }

    #[test]
    fn rate_limits_and_a_missing_repository_are_mapped() {
        let now = Local.with_ymd_and_hms(2026, 11, 26, 12, 0, 0).unwrap();
        let mut headers = ureq::http::HeaderMap::new();
        headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
        headers.insert("x-ratelimit-reset", (now.timestamp() + 900).to_string().parse().unwrap());
        let until = now + ChronoDuration::minutes(15);
        assert_eq!(status_error_at(403, &headers, now), CheckError::RateLimited { until });

        let mut retry = ureq::http::HeaderMap::new();
        retry.insert("retry-after", "120".parse().unwrap());
        let until = now + ChronoDuration::minutes(2);
        assert_eq!(status_error_at(429, &retry, now), CheckError::RateLimited { until });

        // Without a readable time the limit is assumed to last an hour.
        let mut bare = ureq::http::HeaderMap::new();
        bare.insert("x-ratelimit-remaining", "0".parse().unwrap());
        let until = now + ChronoDuration::hours(1);
        assert_eq!(status_error_at(403, &bare, now), CheckError::RateLimited { until });

        let none = ureq::http::HeaderMap::new();
        assert_eq!(status_error_at(404, &none, now), CheckError::RepositoryNotFound);
        assert_eq!(
            status_error_at(403, &none, now),
            CheckError::Http(403),
            "a 403 without limit headers is not a limit"
        );
        assert_eq!(status_error_at(500, &none, now), CheckError::Http(500));
    }

    #[test]
    fn the_running_version_and_tags_parse() {
        assert_eq!(current_version().to_string(), env!("CARGO_PKG_VERSION"));
        assert_eq!(parse_tag("v0.2.0-beta.1"), Some(version("0.2.0-beta.1")));
        assert_eq!(parse_tag(" 0.2.0 "), Some(version("0.2.0")));
        assert_eq!(parse_tag("nightly"), None);
    }
}
