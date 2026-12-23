//! Stable releases for the Windows x64 desktop app only. No account data,
//! Git checkout, shell, browser or access token is required.
use std::{
    fs,
    io::{self, Read as _, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use futures::StreamExt;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use wreq::{Client, redirect::Policy};

const LATEST: &str = "https://api.github.com/repos/maximalang/clover/releases/latest";
const DOWNLOAD: &str = "https://github.com/maximalang/clover/releases/download";
const MAX_SIZE: u64 = 128 * 1024 * 1024;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Minimum wait advertised by the release endpoint. The desktop scheduler
/// observes this for automatic checks and manual clicks alike.
#[derive(Debug)]
pub struct RetryUpdateAfter(pub Duration);

impl std::fmt::Display for RetryUpdateAfter {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "release endpoint requested a wait of {}s",
            self.0.as_secs()
        )
    }
}

impl std::error::Error for RetryUpdateAfter {}

fn release_wait(code: u16, headers: &http::HeaderMap) -> Option<Duration> {
    if !matches!(code, 403 | 429 | 503) {
        return None;
    }
    let retry = crate::providers::shared::availability::retry_after(headers);
    let remaining = headers
        .get("x-ratelimit-remaining")
        .is_some_and(|v| v == "0");
    let reset = remaining
        .then(|| {
            headers
                .get("x-ratelimit-reset")?
                .to_str()
                .ok()?
                .parse::<u64>()
                .ok()
        })
        .flatten()
        .map(|reset| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            Duration::from_secs(reset.saturating_sub(now).max(1))
        });
    // GitHub secondary limits may have no Retry-After header.
    retry
        .max(reset)
        .or_else(|| matches!(code, 403 | 429).then_some(Duration::from_secs(3600)))
}

fn require_success(response: wreq::Response) -> Result<wreq::Response> {
    if let Some(wait) = release_wait(response.status().as_u16(), response.headers()) {
        return Err(Box::new(RetryUpdateAfter(wait)));
    }
    Ok(response.error_for_status()?)
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    prerelease: bool,
    draft: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

impl Release {
    fn select(&self, current: &Version) -> Result<Option<&Asset>> {
        let next = Version::parse(
            self.tag_name
                .strip_prefix('v')
                .ok_or("invalid release tag")?,
        )?;
        if self.draft
            || self.prerelease
            || !next.pre.is_empty()
            || !next.build.is_empty()
            || &next <= current
        {
            return Ok(None);
        }
        let mut files = self.assets.iter().filter(|a| a.name == "clover.exe");
        let asset = files.next().ok_or("missing Windows executable")?;
        let hash = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .ok_or("missing SHA-256")?;
        if files.next().is_some()
            || !(1..=MAX_SIZE).contains(&asset.size)
            || hash.len() != 64
            || !hash.bytes().all(|c| c.is_ascii_hexdigit())
            || asset.browser_download_url != format!("{DOWNLOAD}/v{next}/clover.exe")
        {
            return Err("untrusted asset metadata".into());
        }
        Ok(Some(asset))
    }
}

async fn stream_checked(
    response: wreq::Response,
    out: &mut impl Write,
    asset: &Asset,
) -> Result<()> {
    let mut sha = Sha256::new();
    let mut remaining = asset.size;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or("oversized download")?;
        sha.update(&bytes);
        out.write_all(&bytes)?;
    }
    let digest = format!("sha256:{:x}", sha.finalize());
    if remaining != 0 || asset.digest.as_deref() != Some(&digest) {
        return Err("incomplete or corrupt download".into());
    }
    Ok(())
}

async fn fetch(
    current: &Version,
    dir: &Path,
    available: impl FnOnce(),
) -> Result<Option<NamedTempFile>> {
    // Never redirect the trusted metadata request. Only the asset can move to GitHub's CDN.
    let client = Client::builder()
        .https_only(true)
        .user_agent(concat!("Clover/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .redirect(Policy::custom(|a| {
            if a.previous.len() <= 3
                && a.previous.first().and_then(http::Uri::host) == Some("github.com")
                && a.uri.scheme_str() == Some("https")
                && a.uri.host() == Some("release-assets.githubusercontent.com")
            {
                a.follow()
            } else {
                a.error("unexpected release redirect")
            }
        }))
        .build()?;
    let mut stream = require_success(client.get(LATEST).send().await?)?.bytes_stream();
    let mut metadata = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if metadata.len() + chunk.len() > 1024 * 1024 {
            return Err("release metadata too large".into());
        }
        metadata.extend_from_slice(&chunk);
    }
    let release: Release = serde_json::from_slice(&metadata)?;
    let Some(asset) = release.select(current)? else {
        return Ok(None);
    };
    // Announce a real update before downloading it; installation still requires an intact file.
    available();
    let response = require_success(client.get(&asset.browser_download_url).send().await?)?;
    let mut staged = NamedTempFile::new_in(dir)?;
    stream_checked(response, &mut staged, asset).await?;
    staged.as_file().sync_all()?;
    Ok(Some(staged))
}

fn install(candidate: &Path) -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    // Keep a durable, unique rollback copy even if self-replace fails after
    // moving the currently running image. Never touch the settings directory.
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("no application directory"))?;
    let mut previous = tempfile::Builder::new()
        .prefix("clover-previous-")
        .suffix(".bak")
        .tempfile_in(dir)?;
    io::copy(&mut fs::File::open(&exe)?, &mut previous)?;
    previous.as_file().sync_all()?;
    let (_, backup) = previous.keep()?;
    if let Err(e) = self_replace::self_replace(candidate) {
        if !exe.try_exists()? {
            fs::copy(&backup, &exe)?;
        }
        return Err(e);
    }
    Ok(backup)
}

// A normal window close may cancel a download, never the short commit phase.
static STOPPING: Mutex<bool> = Mutex::new(false);

/// Synchronize with final replacement when the desktop window exits.
pub fn shutdown() {
    *STOPPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
}

/// Install a verified newer desktop release for the next normal launch.
/// Returns `false` when already current or shutting down.
/// # Errors
/// Returns a failure on network, metadata, integrity or filesystem errors.
#[cfg(all(windows, target_arch = "x86_64"))]
pub async fn update_desktop() -> Result<bool> {
    update_desktop_with_progress(|| {}).await
}

/// As `update_desktop`, but notify the window once a newer trusted asset is available.
/// # Errors
/// Returns the same network, integrity and filesystem errors as `update_desktop`.
#[cfg(all(windows, target_arch = "x86_64"))]
pub async fn update_desktop_with_progress(available: impl FnOnce()) -> Result<bool> {
    if crate::config::ClewdrConfig::desktop_no_fs() {
        return Err("desktop file writes disabled".into());
    }
    let exe = std::env::current_exe()?.canonicalize()?;
    let lock_path = exe.with_extension("update.lock");
    let update_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    update_lock
        .try_lock()
        .map_err(|_| io::Error::other("another update is active"))?;
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let Some(staged) = fetch(
        &current,
        exe.parent().ok_or("no application directory")?,
        available,
    )
    .await?
    else {
        return Ok(false);
    };
    let stopping = STOPPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *stopping {
        return Ok(false);
    }
    // Another running window may have already installed this exact release.
    if fs::metadata(&exe)?.len() == staged.as_file().metadata()?.len() {
        let hash = |path: &Path| -> io::Result<_> {
            let mut sha = Sha256::new();
            let mut input = fs::File::open(path)?;
            let mut buf = [0; 8192];
            loop {
                let read = input.read(&mut buf)?;
                if read == 0 {
                    break;
                }
                sha.update(&buf[..read]);
            }
            Ok(sha.finalize())
        };
        if hash(&exe)? == hash(staged.path())? {
            return Ok(true);
        }
    }
    install(staged.path())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updater_observes_github_wait_headers_without_retrying() {
        let limit = |status, retry: Option<&str>, reset: Option<u64>| {
            let mut r = http::Response::builder().status(status);
            if let Some(value) = retry {
                r = r.header("retry-after", value);
            }
            if let Some(value) = reset {
                r = r
                    .header("x-ratelimit-remaining", "0")
                    .header("x-ratelimit-reset", value.to_string());
            }
            release_wait(status, r.body(()).unwrap().headers()).map(|v| v.as_secs())
        };
        assert_eq!(limit(429, Some("120"), None), Some(120));
        assert_eq!(limit(503, Some("90"), None), Some(90));
        assert_eq!(limit(403, None, None), Some(3600));
        assert_eq!(limit(503, None, None), None);
        let reset = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 7200;
        assert!(
            limit(403, Some("10"), Some(reset)).is_some_and(|sec| (7100..=7200).contains(&sec))
        );
        assert_eq!(limit(200, Some("90"), None), None);
    }

    fn fixture() -> Release {
        Release {
            tag_name: "v0.15.0".into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: "clover.exe".into(),
                size: 2,
                browser_download_url: format!("{DOWNLOAD}/v0.15.0/clover.exe"),
                digest: Some(format!("sha256:{:x}", Sha256::digest(b"MZ"))),
            }],
        }
    }

    #[test]
    fn desktop_release_never_downgrades_or_uses_foreign_assets() {
        let current = Version::new(0, 14, 0);
        assert!(fixture().select(&current).unwrap().is_some());
        for version in ["v0.13.8", "v0.14.0", "v0.15.0-rc.1", "v0.15.0+build"] {
            let mut r = fixture();
            r.tag_name = version.into();
            assert!(r.select(&current).unwrap().is_none());
        }
        let mut r = fixture();
        r.draft = true;
        assert!(r.select(&current).unwrap().is_none());
        let mut r = fixture();
        r.prerelease = true;
        assert!(r.select(&current).unwrap().is_none());
        let mut r = fixture();
        r.assets[0].browser_download_url = "https://github.com/other/clover.exe".into();
        assert!(r.select(&current).is_err());
        let mut r = fixture();
        r.assets[0].digest = None;
        assert!(r.select(&current).is_err());
        let mut r = fixture();
        r.assets[0].size = MAX_SIZE + 1;
        assert!(r.select(&current).is_err());
        let mut r = fixture();
        r.assets.push(fixture().assets.remove(0));
        assert!(r.select(&current).is_err());
    }

    #[tokio::test]
    async fn desktop_release_rejects_truncated_corrupt_and_excess_bytes() {
        let r = fixture();
        let asset = &r.assets[0];
        for (body, ok) in [
            ("MZ", true),
            ("M", false),
            ("MX", false),
            ("MZextra", false),
        ] {
            let mut out = Vec::new();
            let response = wreq::Response::from(http::Response::new(body));
            assert_eq!(stream_checked(response, &mut out, asset).await.is_ok(), ok);
        }
    }

    // Invoke only on a disposable copy of the test executable. No live install,
    // remote input, user profile or config is used by this test.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires a disposable update test directory"]
    fn desktop_release_replaces_running_copy_and_keeps_backup() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(exe.file_name().unwrap(), "clover-swap-test.exe");
        let dir = exe.parent().unwrap();
        let before = std::fs::read(&exe).unwrap();
        let candidate = dir.join("tested-release.exe");
        let expected = std::fs::read(&candidate).unwrap();
        assert_ne!(before, expected);
        let backup = install(&candidate).unwrap();
        assert_eq!(std::fs::read(backup).unwrap(), before);
        assert_eq!(std::fs::read(exe).unwrap(), expected);
    }

    #[tokio::test]
    #[ignore = "fetches public GitHub release into a temporary directory, never installs it"]
    async fn desktop_release_verify_published_asset() {
        let dir = tempfile::tempdir().unwrap();
        let staged = fetch(&Version::new(0, 0, 0), dir.path(), || {})
            .await
            .unwrap()
            .unwrap();
        let bytes = std::fs::read(staged.path()).unwrap();
        assert!(bytes.starts_with(b"MZ"));
        println!("downloaded sha256={:x}", Sha256::digest(&bytes));
    }
}
