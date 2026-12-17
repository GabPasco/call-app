//! Self-update from GitHub Releases.
//!
//! Releases of [`REPO`] are checked a few seconds after launch and then every
//! few hours. On the [`UpdateChannel::Stable`] channel, only stable tags
//! (`v1.2.3`) are considered; on [`UpdateChannel::Beta`], GitHub pre-releases
//! (`v1.2.3-beta.1`, etc.) are included too. If a matching release is newer
//! than this build, the [`ASSET_NAME`] asset is downloaded next to the running
//! exe, checked against the `<asset>.sha256` file published with it, and
//! swapped in:
//!
//! 1. the running `call-app.exe` is renamed to `call-app.exe.old` (Windows allows
//!    renaming a running exe, just not overwriting it),
//! 2. the download is renamed to `call-app.exe`,
//! 3. the next launch deletes the `.old` file.
//!
//! The new version runs from the next start; the UI offers "Restart now". Nothing
//! is downloaded automatically while a call is ringing or in progress.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::call::{Phase, Shared, lock};
use crate::config::UpdateChannel;

/// `owner/name` of the GitHub repository whose releases are installed.
/// Override at build time with the `CALL_APP_UPDATE_REPO` environment variable.
pub const REPO: &str = match option_env!("CALL_APP_UPDATE_REPO") {
    Some(r) => r,
    None => "GabPasco/call-app",
};

/// The release asset holding this platform's exe. Its checksum is `<ASSET_NAME>.sha256`.
pub const ASSET_NAME: &str = "call-app-windows-x86_64.exe";

const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How often a found update retries while a call blocks the download.
const BUSY_RETRY: Duration = Duration::from_secs(60);
/// Refuse absurd downloads (the exe is a few tens of MB).
const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
/// Upper bound on GitHub release pages fetched on the Beta channel (100 releases/page).
const MAX_RELEASE_PAGES: usize = 3;

/// The path this process was started from, captured by [`init`] before any rename.
static EXE_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("CARGO_PKG_VERSION is semver")
}

/// A newer release that can be installed.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: Version,
    /// True if published as a GitHub pre-release or with a semver pre-release suffix.
    pub prerelease: bool,
    /// The release page, for a manual download if installing fails.
    pub page_url: String,
    asset_url: String,
    asset_size: u64,
    checksum_url: String,
}

impl Release {
    fn allowed_on(&self, channel: UpdateChannel) -> bool {
        !self.prerelease || channel == UpdateChannel::Beta
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Status {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading {
        version: Version,
        /// 0.0 to 1.0.
        progress: f32,
    },
    /// Swapped in; runs from the next start.
    Installed(Version),
    Failed {
        error: String,
        page_url: Option<String>,
    },
}

impl Status {
    /// A check or download is running.
    pub fn is_busy(&self) -> bool {
        matches!(self, Status::Checking | Status::Downloading { .. })
    }
}

/// Call once at startup: remembers the exe path and removes the previous
/// version left behind by the last update.
pub fn init() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = EXE_PATH.set(exe.clone());
    std::thread::Builder::new()
        .name("update-cleanup".into())
        .spawn(move || {
            let old = sibling(&exe, "old");
            // Right after "Restart now" the old process may still be exiting.
            for _ in 0..10 {
                match std::fs::remove_file(&old) {
                    Ok(()) => {
                        tracing::info!("removed the previous version ({})", old.display());
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
            }
        })
        .ok();
}

/// The exe's install path (stable across updates, which swap the file in place).
pub fn exe_path() -> Result<PathBuf> {
    match EXE_PATH.get() {
        Some(p) => Ok(p.clone()),
        None => std::env::current_exe().context("finding the app's location"),
    }
}

/// `call-app.exe` → `call-app.exe.<ext>`, in the same folder.
fn sibling(exe: &Path, ext: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(ext);
    exe.with_file_name(name)
}

/// Start the installed version with the same arguments, minus `--background` so
/// the window shows. Call after shutting down and releasing the single-instance
/// guard.
pub fn restart() -> Result<()> {
    let exe = exe_path()?;
    std::process::Command::new(&exe)
        .args(std::env::args_os().skip(1).filter(|a| a.as_os_str() != "--background"))
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    Ok(())
}

// ---------------------------------------------------------------- GitHub

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

pub fn http_client() -> Result<reqwest::Client> {
    // reqwest is built without a bundled crypto provider; use ring like iroh does.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .user_agent(concat!("call-app/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .build()
        .context("creating the HTTP client")
}

/// Extract the `rel="next"` URL from a GitHub `Link` header.
fn next_page_url(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let link = headers.get(reqwest::header::LINK)?.to_str().ok()?;
    for part in link.split(',') {
        let mut segments = part.split(';');
        let url = segments.next()?.trim();
        let is_next = segments.any(|s| s.trim() == r#"rel="next""#);
        if is_next
            && let Some(inner) = url.strip_prefix('<').and_then(|s| s.strip_suffix('>'))
            && inner.starts_with("https://api.github.com/")
        {
            return Some(inner.to_string());
        }
    }
    None
}

/// The latest matching release for `channel`, if it is newer than this build.
pub async fn check_latest(
    client: &reqwest::Client,
    channel: UpdateChannel,
) -> Result<Option<Release>> {
    let current = current_version();
    match channel {
        UpdateChannel::Stable => {
            let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
            let resp = client
                .get(&url)
                .header(reqwest::header::ACCEPT, "application/vnd.github+json")
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .context("couldn't reach GitHub")?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                // No release published yet.
                return Ok(None);
            }
            let resp = resp
                .error_for_status()
                .context("GitHub refused the update check")?;
            let gh: GhRelease = resp.json().await.context("reading the release info")?;
            parse_release(gh, &current, channel)
        }
        UpdateChannel::Beta => {
            let mut url = format!("https://api.github.com/repos/{REPO}/releases?per_page=100");
            let mut all = Vec::new();
            for _ in 0..MAX_RELEASE_PAGES {
                let resp = client
                    .get(&url)
                    .header(reqwest::header::ACCEPT, "application/vnd.github+json")
                    .timeout(Duration::from_secs(20))
                    .send()
                    .await
                    .context("couldn't reach GitHub")?;
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    break;
                }
                let resp = resp
                    .error_for_status()
                    .context("GitHub refused the update check")?;
                let next = next_page_url(resp.headers());
                let page: Vec<GhRelease> =
                    resp.json().await.context("reading the release list")?;
                let empty = page.is_empty();
                all.extend(page);
                match next {
                    Some(next_url) if !empty => url = next_url,
                    _ => break,
                }
            }
            select_release(all, &current, channel)
        }
    }
}

fn parse_tag_version(tag: &str) -> Result<Version> {
    let tag = tag.trim();
    Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .with_context(|| format!("release tag {tag:?} is not a version like v1.2.3"))
}

fn is_eligible(gh: &GhRelease, version: &Version, current: &Version, channel: UpdateChannel) -> bool {
    if gh.draft || version.cmp_precedence(current).is_le() {
        return false;
    }
    match channel {
        UpdateChannel::Stable => !gh.prerelease && version.pre.is_empty(),
        UpdateChannel::Beta => true,
    }
}

fn release_from_gh(gh: GhRelease, version: Version) -> Result<Release> {
    let tag = gh.tag_name.trim();
    let find = |name: &str| gh.assets.iter().find(|a| a.name == name);
    let Some(asset) = find(ASSET_NAME) else {
        bail!("release {tag} has no {ASSET_NAME}");
    };
    let checksum_name = format!("{ASSET_NAME}.sha256");
    let Some(checksum) = find(&checksum_name) else {
        bail!("release {tag} has no {checksum_name}");
    };
    Ok(Release {
        prerelease: gh.prerelease || !version.pre.is_empty(),
        version,
        page_url: gh.html_url,
        asset_url: asset.browser_download_url.clone(),
        asset_size: asset.size,
        checksum_url: checksum.browser_download_url.clone(),
    })
}

fn parse_release(
    gh: GhRelease,
    current: &Version,
    channel: UpdateChannel,
) -> Result<Option<Release>> {
    if gh.draft || (channel == UpdateChannel::Stable && gh.prerelease) {
        return Ok(None);
    }
    let version = parse_tag_version(&gh.tag_name)?;
    if !is_eligible(&gh, &version, current, channel) {
        return Ok(None);
    }
    release_from_gh(gh, version).map(Some)
}

fn select_release(
    releases: Vec<GhRelease>,
    current: &Version,
    channel: UpdateChannel,
) -> Result<Option<Release>> {
    let mut best: Option<Release> = None;
    let mut rejected_best: Option<(Version, anyhow::Error)> = None;

    for gh in releases {
        if gh.draft || (channel == UpdateChannel::Stable && gh.prerelease) {
            continue;
        }
        let version = match parse_tag_version(&gh.tag_name) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("skipping release: {e}");
                continue;
            }
        };
        if !is_eligible(&gh, &version, current, channel) {
            continue;
        }
        match release_from_gh(gh, version.clone()) {
            Ok(rel) => {
                if best
                    .as_ref()
                    .is_none_or(|cur| rel.version.cmp_precedence(&cur.version).is_gt())
                {
                    best = Some(rel);
                }
            }
            Err(e) => {
                tracing::warn!("skipping incomplete release: {e}");
                if rejected_best
                    .as_ref()
                    .is_none_or(|(v, _)| version.cmp_precedence(v).is_gt())
                {
                    rejected_best = Some((version, e));
                }
            }
        }
    }

    if let Some(rel) = best {
        return Ok(Some(rel));
    }
    if let Some((_, err)) = rejected_best {
        return Err(err);
    }
    Ok(None)
}

/// Accepts `sha256sum` output (`<hex>  <file>`, one or more lines) or a bare hash.
fn parse_checksum(text: &str) -> Option<[u8; 32]> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let line = match lines.as_slice() {
        [only] => *only,
        many => many.iter().copied().find(|l| {
            l.split_whitespace()
                .nth(1)
                .is_some_and(|f| f.trim_start_matches('*') == ASSET_NAME)
        })?,
    };
    let hex = line.split_whitespace().next()?;
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

// ---------------------------------------------------------------- install

/// Download `rel`, verify it and swap it in for the running exe.
/// `progress` gets 0.0 to 1.0 as the download proceeds.
pub async fn install(
    client: &reqwest::Client,
    rel: &Release,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    let exe = exe_path()?;
    let checksum_text = client
        .get(&rel.checksum_url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("downloading the checksum")?
        .text()
        .await
        .context("downloading the checksum")?;
    let expected = parse_checksum(&checksum_text).context("the published checksum is malformed")?;

    let staged = sibling(&exe, "new");
    let result = async {
        download_to(client, rel, &staged, &mut progress).await?;
        verify(&staged, rel.asset_size, &expected)?;
        let (exe, staged) = (exe.clone(), staged.clone());
        tokio::task::spawn_blocking(move || swap_in(&exe, &staged))
            .await
            .context("installing")?
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
}

async fn download_to(
    client: &reqwest::Client,
    rel: &Release,
    dest: &Path,
    progress: &mut impl FnMut(f32),
) -> Result<()> {
    let mut resp = client
        .get(&rel.asset_url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("downloading the update")?;
    let total = resp.content_length().unwrap_or(rel.asset_size).max(1);
    ensure!(total <= MAX_DOWNLOAD, "the update is unexpectedly large");
    let mut file = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("couldn't write to {}", dest.display()))?;
    let mut done = 0u64;
    let mut reported = -1i32;
    while let Some(chunk) = resp.chunk().await.context("downloading the update")? {
        done += chunk.len() as u64;
        ensure!(done <= MAX_DOWNLOAD, "the update is unexpectedly large");
        file.write_all(&chunk)
            .await
            .with_context(|| format!("writing {}", dest.display()))?;
        let pct = (done * 100 / total).min(100) as i32;
        if pct != reported {
            reported = pct;
            progress(pct as f32 / 100.0);
        }
    }
    file.sync_all().await.context("saving the update")?;
    Ok(())
}

fn verify(path: &Path, expected_size: u64, expected_hash: &[u8; 32]) -> Result<()> {
    let bytes = std::fs::read(path).context("reading the downloaded update")?;
    if expected_size > 0 {
        ensure!(
            bytes.len() as u64 == expected_size,
            "the download is incomplete ({} of {expected_size} bytes)",
            bytes.len()
        );
    }
    let hash: [u8; 32] = Sha256::digest(&bytes).into();
    ensure!(
        &hash == expected_hash,
        "the download doesn't match the published checksum"
    );
    #[cfg(windows)]
    ensure!(
        bytes.starts_with(b"MZ"),
        "the download is not a Windows program"
    );
    Ok(())
}

/// Replace `exe` with `staged`. The running exe is moved to `<exe>.old`.
fn swap_in(exe: &Path, staged: &Path) -> Result<()> {
    let old = sibling(exe, "old");
    if let Err(e) = std::fs::remove_file(&old)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        // Still in use by another running copy; keep it and use a fresh name.
        tracing::debug!("could not remove {}: {e}", old.display());
    }
    let old = if old.exists() {
        sibling(exe, &format!("{}.old", std::process::id()))
    } else {
        old
    };
    std::fs::rename(exe, &old).with_context(|| {
        format!(
            "couldn't replace {} (is the folder read-only?)",
            exe.display()
        )
    })?;
    if let Err(e) = std::fs::rename(staged, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(e).with_context(|| format!("couldn't move the update into {}", exe.display()));
    }
    Ok(())
}

// ---------------------------------------------------------------- GUI driver

/// Runs checks and installs for the GUI and publishes their [`Status`].
#[derive(Clone)]
pub struct Updater {
    inner: Arc<Inner>,
}

struct Inner {
    status: Mutex<Status>,
    busy: AtomicBool,
    /// Set when the update channel changes so a busy check or call-wait re-checks.
    recheck: AtomicBool,
    /// Wakes a task sleeping in `BUSY_RETRY` when the channel changes.
    wake: tokio::sync::Notify,
    restart: AtomicBool,
    rt: tokio::runtime::Handle,
    shared: Shared,
}

/// Clears `busy` when a run ends, also on panic.
struct BusyGuard<'a>(&'a AtomicBool);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Updater {
    pub fn new(rt: &tokio::runtime::Handle, shared: Shared) -> Self {
        Self {
            inner: Arc::new(Inner {
                status: Mutex::new(Status::Idle),
                busy: AtomicBool::new(false),
                recheck: AtomicBool::new(false),
                wake: tokio::sync::Notify::new(),
                restart: AtomicBool::new(false),
                rt: rt.clone(),
                shared,
            }),
        }
    }

    pub fn status(&self) -> Status {
        lock(&self.inner.status).clone()
    }

    fn set(&self, status: Status) {
        *lock(&self.inner.status) = status;
        self.inner.shared.repaint();
    }

    /// Pretend a check found `version`, for UI tests.
    #[cfg(test)]
    pub fn offer(&self, version: Version) {
        self.set(Status::Available(Release {
            version,
            prerelease: false,
            page_url: String::new(),
            asset_url: String::new(),
            asset_size: 0,
            checksum_url: String::new(),
        }));
    }

    fn auto_enabled(&self) -> bool {
        self.inner.shared.config().auto_update
    }

    fn channel(&self) -> UpdateChannel {
        self.inner.shared.config().update_channel
    }

    /// Ringing or in a call: don't take bandwidth from it.
    fn call_active(&self) -> bool {
        let phase = &self.inner.shared.state().phase;
        phase.is_in_call() || matches!(phase, Phase::Outgoing { .. } | Phase::Incoming { .. })
    }

    /// Check now and again every few hours while automatic updates are on.
    /// Debug builds don't check on their own (they'd replace `target\debug`).
    pub fn start_background(&self) {
        if cfg!(debug_assertions) {
            return;
        }
        let this = self.clone();
        self.inner.rt.spawn(async move {
            tokio::time::sleep(FIRST_CHECK_DELAY).await;
            loop {
                if this.auto_enabled() {
                    this.run(true).await;
                }
                tokio::time::sleep(CHECK_EVERY).await;
            }
        });
    }

    /// Check for an update; with `install`, also download and install it.
    pub fn check(&self, install: bool) {
        let this = self.clone();
        self.inner.rt.spawn(async move { this.run(install).await });
    }

    /// Call after changing `config.update_channel`: clears any stale check result
    /// immediately and schedules a fresh check for the new channel, even if a
    /// previous check or call-wait is still busy.
    pub fn on_channel_changed(&self) {
        let mut cleared = false;
        {
            let mut status = lock(&self.inner.status);
            if matches!(*status, Status::Downloading { .. } | Status::Installed(_)) {
                return;
            }
            if !matches!(*status, Status::Idle | Status::Checking) {
                *status = Status::Idle;
                cleared = true;
            }
        }
        if cleared {
            self.inner.shared.repaint();
        }
        self.inner.recheck.store(true, Ordering::SeqCst);
        self.inner.wake.notify_waiters();
        self.check(false);
    }

    /// Atomically claim `Status::Available` and transition to `Downloading` if the
    /// release is still allowed on the current channel.
    fn claim_available_for_download(&self, expected: Option<&Release>) -> Option<Release> {
        let mut status = lock(&self.inner.status);
        let Status::Available(rel) = status.clone() else {
            return None;
        };
        if let Some(exp) = expected
            && &rel != exp
        {
            return None;
        }
        if !rel.allowed_on(self.channel()) {
            *status = Status::Idle;
            drop(status);
            self.inner.shared.repaint();
            return None;
        }
        *status = Status::Downloading {
            version: rel.version.clone(),
            progress: 0.0,
        };
        drop(status);
        self.inner.shared.repaint();
        Some(rel)
    }

    /// Install the update found by the last check, if it still matches the active channel.
    pub fn install_available(&self) {
        let this = self.clone();
        self.inner.rt.spawn(async move {
            if this.inner.busy.swap(true, Ordering::SeqCst) {
                return;
            }
            {
                let _guard = BusyGuard(&this.inner.busy);
                let Some(rel) = this.claim_available_for_download(None) else {
                    return;
                };
                match http_client() {
                    Ok(client) => this.install_with(&client, rel).await,
                    Err(e) => this.fail(e, Some(rel.page_url)),
                }
            }
            if this.inner.recheck.load(Ordering::SeqCst)
                && !matches!(this.status(), Status::Installed(_))
            {
                this.check(false);
            }
        });
    }

    async fn run(&self, mut install: bool) {
        loop {
            if self.inner.busy.swap(true, Ordering::SeqCst) {
                return;
            }
            {
                let _guard = BusyGuard(&self.inner.busy);
                self.run_once(install).await;
            }
            // If `on_channel_changed` set `recheck` right as we released `busy`,
            // pick it up so the new channel is always checked.
            if self.inner.recheck.load(Ordering::SeqCst)
                && !matches!(self.status(), Status::Installed(_))
            {
                install = false;
                continue;
            }
            return;
        }
    }

    async fn run_once(&self, mut install: bool) {
        if matches!(self.status(), Status::Installed(_)) {
            return; // already done; waiting for a restart
        }
        let client = match http_client() {
            Ok(c) => c,
            Err(e) => return self.fail(e, None),
        };
        loop {
            self.inner.recheck.store(false, Ordering::SeqCst);
            let channel = self.channel();
            self.set(Status::Checking);
            let res = check_latest(&client, channel).await;
            if self.channel() != channel || self.inner.recheck.load(Ordering::SeqCst) {
                install = false;
                continue;
            }
            let rel = match res {
                Ok(Some(rel)) => rel,
                Ok(None) => return self.set(Status::UpToDate),
                Err(e) => return self.fail(e, None),
            };
            tracing::info!("update available ({channel:?}): {}", rel.version);
            self.set(Status::Available(rel.clone()));
            if !install {
                if self.inner.recheck.load(Ordering::SeqCst) {
                    continue;
                }
                return;
            }
            let mut channel_changed = false;
            while self.call_active() {
                let notified = self.inner.wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.channel() != channel || self.inner.recheck.load(Ordering::SeqCst) {
                    channel_changed = true;
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(BUSY_RETRY) => {}
                    _ = &mut notified => {}
                }
                if self.channel() != channel || self.inner.recheck.load(Ordering::SeqCst) {
                    channel_changed = true;
                    break;
                }
                if !self.auto_enabled() || self.status() != Status::Available(rel.clone()) {
                    return;
                }
            }
            if channel_changed {
                install = false;
                continue;
            }
            if self.channel() != channel || self.inner.recheck.load(Ordering::SeqCst) {
                install = false;
                continue;
            }
            let Some(rel) = self.claim_available_for_download(Some(&rel)) else {
                if self.channel() != channel || self.inner.recheck.load(Ordering::SeqCst) {
                    install = false;
                    continue;
                }
                return;
            };
            self.install_with(&client, rel).await;
            return;
        }
    }

    async fn install_with(&self, client: &reqwest::Client, rel: Release) {
        let version = rel.version.clone();
        self.set(Status::Downloading {
            version: version.clone(),
            progress: 0.0,
        });
        let progress = |p: f32| {
            self.set(Status::Downloading {
                version: version.clone(),
                progress: p,
            })
        };
        match install(client, &rel, progress).await {
            Ok(()) => {
                tracing::info!("installed call-app {version}; it runs from the next start");
                self.set(Status::Installed(version));
            }
            Err(e) => self.fail(e, Some(rel.page_url)),
        }
    }

    fn fail(&self, e: anyhow::Error, page_url: Option<String>) {
        tracing::warn!("update failed: {e:#}");
        self.set(Status::Failed {
            error: format!("{e:#}"),
            page_url,
        });
    }

    /// Ask `main` to start the new version once the window has closed.
    pub fn request_restart(&self) {
        self.inner.restart.store(true, Ordering::Release);
    }

    pub fn restart_requested(&self) -> bool {
        self.inner.restart.load(Ordering::Acquire)
    }
}

// ---------------------------------------------------------------- CLI

/// `call-app update [--check] [--channel stable|beta]`.
pub fn run_cli(
    rt: &tokio::runtime::Handle,
    check_only: bool,
    channel: UpdateChannel,
) -> Result<()> {
    rt.block_on(async {
        let client = http_client()?;
        println!(
            "call-app {} ({}) — checking github.com/{REPO}…",
            current_version(),
            channel.label().to_lowercase(),
        );
        let Some(rel) = check_latest(&client, channel).await? else {
            println!("You're on the latest version.");
            return Ok(());
        };
        println!("Version {} is available: {}", rel.version, rel.page_url);
        if check_only {
            return Ok(());
        }
        let mut last = -1i32;
        install(&client, &rel, |p| {
            let step = (p * 10.0) as i32;
            if step != last {
                last = step;
                println!("  downloading… {:>3}%", step * 10);
            }
        })
        .await?;
        println!(
            "Installed {}. It runs the next time you start call-app.",
            rel.version
        );
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gh(tag: &str, assets: &[&str]) -> GhRelease {
        GhRelease {
            tag_name: tag.into(),
            html_url: format!("https://github.com/{REPO}/releases/tag/{tag}"),
            draft: false,
            prerelease: false,
            assets: assets
                .iter()
                .map(|n| GhAsset {
                    name: n.to_string(),
                    browser_download_url: format!("https://example.com/{n}"),
                    size: 42,
                })
                .collect(),
        }
    }

    fn gh_pre(tag: &str, assets: &[&str]) -> GhRelease {
        let mut r = gh(tag, assets);
        r.prerelease = true;
        r
    }

    const BOTH: &[&str] = &[ASSET_NAME, "call-app-windows-x86_64.exe.sha256"];

    #[test]
    fn newer_release_is_offered() {
        let cur = Version::new(0, 1, 0);
        let rel = parse_release(gh("v0.2.0", BOTH), &cur, UpdateChannel::Stable)
            .unwrap()
            .unwrap();
        assert_eq!(rel.version, Version::new(0, 2, 0));
        assert_eq!(rel.asset_size, 42);
        assert!(rel.asset_url.ends_with(ASSET_NAME));
        assert!(rel.checksum_url.ends_with(".sha256"));
        // Tags without the "v" work too.
        assert!(
            parse_release(gh("0.1.1", BOTH), &cur, UpdateChannel::Stable)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn same_older_and_prerelease_are_ignored_on_stable() {
        let cur = Version::new(0, 2, 0);
        assert_eq!(
            parse_release(gh("v0.2.0", BOTH), &cur, UpdateChannel::Stable).unwrap(),
            None
        );
        assert_eq!(
            parse_release(gh("v0.1.9", BOTH), &cur, UpdateChannel::Stable).unwrap(),
            None
        );
        assert_eq!(
            parse_release(gh("v0.3.0-beta.1", BOTH), &cur, UpdateChannel::Stable).unwrap(),
            None
        );
        let mut draft = gh("v9.0.0", BOTH);
        draft.draft = true;
        assert_eq!(
            parse_release(draft, &cur, UpdateChannel::Stable).unwrap(),
            None
        );
        assert_eq!(
            parse_release(gh_pre("v9.0.0", BOTH), &cur, UpdateChannel::Stable).unwrap(),
            None
        );
    }

    #[test]
    fn beta_channel_selects_highest_prerelease_or_stable() {
        let cur = Version::new(0, 2, 0);
        let mut draft = gh_pre("v9.0.0-beta.1", BOTH);
        draft.draft = true;
        // Hotfix v0.2.1 appears first (newer created_at), but v0.3.0-beta.10 has higher semver.
        let releases = vec![
            gh("v0.2.1", BOTH),
            gh_pre("v0.3.0-beta.2", BOTH),
            gh_pre("v0.3.0-beta.10", BOTH),
            gh_pre("v0.3.0-beta.1", BOTH),
            gh("nightly", BOTH),
            draft,
        ];
        let rel = select_release(releases, &cur, UpdateChannel::Beta)
            .unwrap()
            .unwrap();
        assert_eq!(rel.version, Version::parse("0.3.0-beta.10").unwrap());
    }

    #[test]
    fn beta_channel_upgrades_across_betas_and_graduates_to_stable() {
        let beta1 = Version::parse("0.3.0-beta.1").unwrap();
        // Same beta is ignored.
        assert_eq!(
            select_release(
                vec![gh_pre("v0.3.0-beta.1", BOTH), gh("v0.2.0", BOTH)],
                &beta1,
                UpdateChannel::Beta,
            )
            .unwrap(),
            None
        );
        // Newer beta is offered.
        let rel = select_release(
            vec![gh_pre("v0.3.0-beta.2", BOTH), gh_pre("v0.3.0-beta.1", BOTH)],
            &beta1,
            UpdateChannel::Beta,
        )
        .unwrap()
        .unwrap();
        assert_eq!(rel.version, Version::parse("0.3.0-beta.2").unwrap());
        // Final stable release supersedes beta.
        let rel = select_release(
            vec![gh_pre("v0.3.0-beta.2", BOTH), gh("v0.3.0", BOTH)],
            &beta1,
            UpdateChannel::Beta,
        )
        .unwrap()
        .unwrap();
        assert_eq!(rel.version, Version::new(0, 3, 0));
    }

    #[test]
    fn switching_from_beta_to_stable_waits_for_newer_stable() {
        let beta1 = Version::parse("0.3.0-beta.1").unwrap();
        // Does not silently downgrade to older stable or install newer betas.
        assert_eq!(
            parse_release(gh("v0.2.0", BOTH), &beta1, UpdateChannel::Stable).unwrap(),
            None
        );
        assert_eq!(
            parse_release(gh_pre("v0.3.0-beta.2", BOTH), &beta1, UpdateChannel::Stable).unwrap(),
            None
        );
        // Picks up the stable release once it ships.
        let rel = parse_release(gh("v0.3.0", BOTH), &beta1, UpdateChannel::Stable)
            .unwrap()
            .unwrap();
        assert_eq!(rel.version, Version::new(0, 3, 0));
    }

    #[test]
    fn missing_assets_or_bad_tag_are_errors() {
        let cur = Version::new(0, 1, 0);
        assert!(parse_release(gh("v0.2.0", &[ASSET_NAME]), &cur, UpdateChannel::Stable).is_err());
        assert!(parse_release(gh("v0.2.0", &["other.exe"]), &cur, UpdateChannel::Stable).is_err());
        assert!(parse_release(gh("latest", BOTH), &cur, UpdateChannel::Stable).is_err());
        assert!(
            select_release(
                vec![gh_pre("v0.2.0-beta.1", &[ASSET_NAME])],
                &cur,
                UpdateChannel::Beta,
            )
            .is_err()
        );
    }

    #[test]
    fn incomplete_beta_does_not_block_complete_releases() {
        let cur = Version::new(0, 2, 0);
        let releases = vec![
            gh_pre("v0.4.0-beta.2", &[ASSET_NAME]), // missing checksum
            gh_pre("v0.4.0-beta.1", BOTH),
            gh("v0.3.1", BOTH),
        ];
        let rel = select_release(releases, &cur, UpdateChannel::Beta)
            .unwrap()
            .unwrap();
        assert_eq!(rel.version, Version::parse("0.4.0-beta.1").unwrap());
    }

    #[test]
    fn build_metadata_does_not_trigger_upgrade() {
        let cur = Version::parse("0.2.0+build.1").unwrap();
        assert_eq!(
            parse_release(gh("v0.2.0+build.2", BOTH), &cur, UpdateChannel::Stable).unwrap(),
            None
        );
        assert_eq!(
            select_release(
                vec![gh("v0.2.0+build.2", BOTH)],
                &cur,
                UpdateChannel::Beta,
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn link_header_extracts_next_github_page() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(next_page_url(&headers), None);

        headers.insert(
            reqwest::header::LINK,
            r#"<https://api.github.com/repos/o/r/releases?per_page=100&page=1>; rel="prev", <https://api.github.com/repos/o/r/releases?per_page=100&page=3>; rel="next", <https://api.github.com/repos/o/r/releases?per_page=100&page=5>; rel="last""#
                .parse()
                .unwrap(),
        );
        assert_eq!(
            next_page_url(&headers).as_deref(),
            Some("https://api.github.com/repos/o/r/releases?per_page=100&page=3")
        );

        headers.insert(
            reqwest::header::LINK,
            r#"<https://evil.example.com/releases?page=2>; rel="next""#
                .parse()
                .unwrap(),
        );
        assert_eq!(next_page_url(&headers), None);
    }

    #[test]
    fn channel_switch_rejects_stale_beta_release_before_download() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "call-app-updater-channel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = crate::config::ConfigStore::at(dir.join("config.toml"));
        let cfg = crate::config::Config {
            update_channel: UpdateChannel::Beta,
            ..Default::default()
        };
        let log_cfg = crate::call_log::CallLogConfig {
            dir: dir.join("logs"),
            profile: None,
            force_disabled: true,
        };
        let shared = Shared::new(cfg, store, log_cfg, Arc::new(|| {}));
        let updater = Updater::new(rt.handle(), shared.clone());

        let beta_rel = parse_release(
            gh_pre("v0.3.0-beta.1", BOTH),
            &Version::new(0, 2, 0),
            UpdateChannel::Beta,
        )
        .unwrap()
        .unwrap();
        assert!(beta_rel.prerelease);
        assert!(beta_rel.allowed_on(UpdateChannel::Beta));
        assert!(!beta_rel.allowed_on(UpdateChannel::Stable));

        // Simulate a beta release found while on Beta, then user switches to Stable.
        updater.set(Status::Available(beta_rel.clone()));
        shared.edit_config(|c| c.update_channel = UpdateChannel::Stable);

        // Even before `on_channel_changed` runs, claiming the stale beta for download is blocked.
        assert_eq!(updater.claim_available_for_download(None), None);
        assert_eq!(updater.status(), Status::Idle);

        // A stable release remains claimable on Stable.
        let stable_rel = parse_release(
            gh("v0.3.0", BOTH),
            &Version::new(0, 2, 0),
            UpdateChannel::Stable,
        )
        .unwrap()
        .unwrap();
        assert!(!stable_rel.prerelease);
        updater.set(Status::Available(stable_rel.clone()));
        assert_eq!(updater.claim_available_for_download(None), Some(stable_rel.clone()));
        assert_eq!(
            updater.status(),
            Status::Downloading {
                version: stable_rel.version,
                progress: 0.0,
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checksum_formats() {
        let hex = "ab".repeat(32);
        assert_eq!(parse_checksum(&hex), Some([0xab; 32]));
        assert_eq!(
            parse_checksum(&format!("{hex}  {ASSET_NAME}\n")),
            Some([0xab; 32])
        );
        let many = format!("{}  other.zip\n{hex} *{ASSET_NAME}\n", "cd".repeat(32));
        assert_eq!(parse_checksum(&many), Some([0xab; 32]));
        assert_eq!(parse_checksum("not a hash"), None);
        assert_eq!(parse_checksum(&"zz".repeat(32)), None);
        assert_eq!(parse_checksum(""), None);
    }

    #[test]
    fn verify_checks_size_hash_and_header() {
        let dir = std::env::temp_dir().join(format!("call-app-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("download.exe");
        let body = b"MZ fake program".to_vec();
        std::fs::write(&path, &body).unwrap();
        let hash: [u8; 32] = Sha256::digest(&body).into();
        assert!(verify(&path, body.len() as u64, &hash).is_ok());
        assert!(verify(&path, 0, &hash).is_ok());
        assert!(verify(&path, 3, &hash).is_err());
        assert!(verify(&path, body.len() as u64, &[0; 32]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn swap_in_moves_running_exe_aside() {
        let dir = std::env::temp_dir().join(format!("call-app-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("call-app.exe");
        let staged = sibling(&exe, "new");
        std::fs::write(&exe, "old").unwrap();
        std::fs::write(&staged, "new").unwrap();
        swap_in(&exe, &staged).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(sibling(&exe, "old")).unwrap(),
            "old"
        );
        assert!(!staged.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
