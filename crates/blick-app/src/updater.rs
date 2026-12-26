//! Built-in Blick updater supporting Stable (`vX.Y.Z`) and Nightly (`nightly-YYYYMMDD-HHMMSS-<sha>`) channels.
//!
//! Fetches GitHub Releases over HTTPS with allowlisted per-hop redirect validation and ETag
//! conditional caching, verifies Ed25519 OpenSSH `SSHSIG` signatures (`SHA256SUMS.sig`) over
//! `SHA256SUMS.txt`, enforces monotonic anti-rollback checks, validates package SHA-256 digests,
//! zip integrity, and macOS bundle identity/codesign, and applies in-place upgrades for macOS
//! `.app` bundles, Windows `.msi` installs, and portable Windows `.zip` folders.

use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// GitHub repository serving Blick releases.
pub const REPOSITORY: &str = "alexvikman/blick";
#[cfg(any(target_os = "macos", test))]
const EXPECTED_BUNDLE_ID: &str = "io.github.alexvikman.blick";
const MAX_FEED_BYTES: usize = 4 * 1024 * 1024;
const MAX_ETAG_BYTES: usize = 256;
const MAX_SUMS_BYTES: usize = 1024 * 1024;
const MAX_SIG_BYTES: usize = 64 * 1024;
const MAX_PACKAGE_BYTES: usize = 256 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

/// OpenSSH `SSHSIG` namespace used to sign stable `vX.Y.Z` release `SHA256SUMS.txt` files.
pub const RELEASE_SIG_NAMESPACE: &str = "blick-release";
/// OpenSSH `SSHSIG` namespace used to sign nightly `SHA256SUMS.txt` files.
pub const NIGHTLY_SIG_NAMESPACE: &str = "blick-nightly";

/// Trusted Ed25519 public keys (`ssh-ed25519 AAAA...`) authorized to sign stable `vX.Y.Z` releases.
pub const RELEASE_KEYS: &[&str] =
    &["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBq4zLkX4Ma+81of5Yn/h5Fentrwq1XP0LIBoG/q7fR8"];

/// Trusted Ed25519 public keys (`ssh-ed25519 AAAA...`) authorized to sign nightly pre-releases.
/// Kept separate from [`RELEASE_KEYS`] so CI nightly credentials can never forge a stable release.
pub const NIGHTLY_KEYS: &[&str] =
    &["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKt9HYEbAHwF+Vg1egjOB5G5UrG3lwSwLFDUBeaiTn4t"];

/// Allowed HTTPS hosts for GitHub API and release asset downloads.
const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Returns the `(namespace, trusted_keys)` pair required to verify `release`.
pub fn signing_policy_for(release: &ReleaseInfo) -> (&'static str, &'static [&'static str]) {
    if release.is_nightly() {
        (NIGHTLY_SIG_NAMESPACE, NIGHTLY_KEYS)
    } else {
        (RELEASE_SIG_NAMESPACE, RELEASE_KEYS)
    }
}

/// Returns `true` only when the running binary is an installed package AND cryptographic signing
/// keys are compiled in for `channel`.
pub fn can_self_install_for_channel(channel: UpdateChannel) -> bool {
    let keys = match channel {
        UpdateChannel::Stable => RELEASE_KEYS,
        UpdateChannel::Nightly => NIGHTLY_KEYS,
    };
    InstallTarget::detect().is_some() && !keys.is_empty()
}

/// Returns `true` only when the running binary is installed AND `release` can be cryptographically
/// verified against compiled-in Ed25519 keys.
pub fn can_self_install_release(release: &ReleaseInfo) -> bool {
    let (_, keys) = signing_policy_for(release);
    InstallTarget::detect().is_some() && !keys.is_empty()
}

/// Verify an OpenSSH `SSHSIG` signature (`SHA256SUMS.sig`) over `sums_bytes` under `namespace`
/// against one of the trusted `allowed_keys` (Ed25519 only). Fails closed when `allowed_keys` is
/// empty.
pub fn verify_checksums_signature(
    sums_bytes: &[u8],
    sig_bytes: &[u8],
    namespace: &str,
    allowed_keys: &[&str],
) -> Result<(), String> {
    if allowed_keys.is_empty() {
        return Err(format!(
            "in-app updates are disabled: no trusted signing keys configured for namespace '{namespace}'"
        ));
    }
    let sig = ssh_key::SshSig::from_pem(sig_bytes)
        .map_err(|e| format!("failed to parse SHA256SUMS.sig as OpenSSH SSHSIG: {e}"))?;
    if sig.namespace() != namespace {
        return Err(format!(
            "SHA256SUMS.sig namespace mismatch (expected '{namespace}', got '{}')",
            sig.namespace()
        ));
    }
    for key_str in allowed_keys {
        let Ok(pk) = key_str.parse::<ssh_key::PublicKey>() else {
            continue;
        };
        if !matches!(pk.algorithm(), ssh_key::Algorithm::Ed25519) {
            continue;
        }
        if pk.verify(namespace, sums_bytes, &sig).is_ok() {
            return Ok(());
        }
    }
    Err("SHA256SUMS.sig failed Ed25519 signature verification against trusted keys".to_string())
}

/// Update channel selectable in Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    Stable,
    Nightly,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        }
    }

    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "stable" => Self::Stable,
            _ => Self::Nightly,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Nightly => "Nightly",
        }
    }
}

/// Commit SHA baked into CI nightly builds via `BLICK_NIGHTLY_COMMIT`.
pub fn current_nightly_commit() -> Option<&'static str> {
    option_env!("BLICK_NIGHTLY_COMMIT")
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Monotonic CI run sequence baked into nightly builds via `BLICK_NIGHTLY_BUILD_SEQ`.
pub fn current_nightly_build_seq() -> Option<u64> {
    option_env!("BLICK_NIGHTLY_BUILD_SEQ")
        .map(str::trim)
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&seq| seq > 0)
}

/// Current Cargo semantic version.
pub fn current_semver() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Human-readable label for the running build (`"v0.1.0"` or `"nightly-3f9f582"`).
pub fn current_version_label() -> String {
    match current_nightly_commit().and_then(short_sha) {
        Some(short) => format!("nightly-{short}"),
        None => format!("v{}", current_semver()),
    }
}

/// First 7 lowercase hex characters of a commit SHA, if valid.
pub fn short_sha(sha: &str) -> Option<String> {
    let sha = sha.trim();
    (sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| sha[..7].to_ascii_lowercase())
}

/// Parse an immutable nightly tag (`nightly-YYYYMMDD-HHMMSS-<sha>`) or legacy `nightly` tag
/// into `(sort_key, short_sha)`.
pub fn parse_nightly_tag(tag: &str, target_commitish: &str) -> Option<(String, String)> {
    if tag == "nightly" {
        return short_sha(target_commitish).map(|sha| ("0".to_string(), sha));
    }
    let rest = tag.strip_prefix("nightly-")?;
    let mut parts = rest.split('-');
    let date = parts.next()?;
    let time = parts.next()?;
    let commit_part = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if time.len() != 6 || !time.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let commit = short_sha(commit_part)?;
    Some((format!("1-{date}-{time}"), commit))
}

pub fn parse_semver_tag(tag: &str) -> Option<&str> {
    let ver = tag.strip_prefix('v')?;
    let parts: Vec<&str> = ver.split('.').collect();
    if parts.len() != 3 || !parts.iter().all(|p| !p.is_empty() && p.parse::<u64>().is_ok()) {
        return None;
    }
    Some(ver)
}

fn semver_tuple(ver: &str) -> (u64, u64, u64) {
    let clean = ver.trim().trim_start_matches('v');
    let mut parts = clean.split('.');
    let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

pub fn is_newer_semver(candidate: &str, current: &str) -> bool {
    semver_tuple(candidate) > semver_tuple(current)
}

/// Release metadata returned by GitHub Releases API.
#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseInfo {
    pub tag_name: String,
    #[serde(default)]
    pub target_commitish: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// A single downloadable file attached to a GitHub Release.
#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

impl ReleaseInfo {
    pub fn is_nightly(&self) -> bool {
        self.tag_name == "nightly" || self.tag_name.starts_with("nightly-")
    }

    pub fn nightly_short_sha(&self) -> Option<String> {
        parse_nightly_tag(&self.tag_name, &self.target_commitish).map(|(_, sha)| sha)
    }

    pub fn asset_version(&self) -> String {
        if self.is_nightly() {
            match self.nightly_short_sha() {
                Some(sha) if self.tag_name != "nightly" => format!("nightly-{sha}"),
                _ => "nightly".to_string(),
            }
        } else {
            parse_semver_tag(&self.tag_name)
                .unwrap_or(&self.tag_name)
                .to_string()
        }
    }

    pub fn display_version(&self) -> String {
        if self.is_nightly() {
            match self.nightly_short_sha() {
                Some(sha) => format!("nightly-{sha}"),
                None => "nightly".to_string(),
            }
        } else {
            format!("v{}", self.asset_version())
        }
    }

    pub fn is_update_for(
        &self,
        running_semver: &str,
        running_nightly_commit: Option<&str>,
        channel: UpdateChannel,
    ) -> bool {
        let running_short = running_nightly_commit.and_then(short_sha);
        match channel {
            UpdateChannel::Stable => {
                if self.is_nightly()
                    || self.prerelease
                    || parse_semver_tag(&self.tag_name).is_none()
                {
                    return false;
                }
                if running_short.is_some() {
                    return semver_tuple(&self.asset_version()) >= semver_tuple(running_semver);
                }
                is_newer_semver(&self.asset_version(), running_semver)
            }
            UpdateChannel::Nightly => {
                if self.is_nightly() {
                    match (self.nightly_short_sha(), running_short) {
                        (Some(avail), Some(running)) => avail != running,
                        (Some(_), None) => true,
                        (None, _) => false,
                    }
                } else {
                    is_newer_semver(&self.asset_version(), running_semver)
                }
            }
        }
    }

    pub fn find_asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// Live state of the built-in updater displayed in Settings and the titlebar.
#[derive(Debug, Clone)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate {
        checked_channel: UpdateChannel,
    },
    Available {
        release: ReleaseInfo,
    },
    Downloading {
        release: ReleaseInfo,
        progress: f32,
    },
    Installed {
        release: ReleaseInfo,
        target: InstallTarget,
    },
    Error(String),
}

/// Detected on-disk installation target for in-place upgrades.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum InstallTarget {
    /// macOS `.app` bundle (e.g. `/Applications/Blick.app`).
    MacApp(PathBuf),
    /// Windows executable in a user-writable directory (portable `.zip`).
    WindowsPortable(PathBuf),
    /// Windows executable installed per-machine via `.msi` (e.g. `C:\Program Files\Blick\blick.exe`).
    WindowsMsi { exe: PathBuf, staging_msi: PathBuf },
}

impl InstallTarget {
    /// Detect whether the currently running binary supports in-place self-updates.
    pub fn detect() -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            let exe = std::env::current_exe().ok()?;
            let exe = fs::canonicalize(&exe).unwrap_or(exe);
            // .../Blick.app/Contents/MacOS/blick-app -> .../Blick.app
            let macos_dir = exe.parent()?;
            let contents_dir = macos_dir.parent()?;
            let app_bundle = contents_dir.parent()?;
            if macos_dir.file_name()? == "MacOS"
                && contents_dir.file_name()? == "Contents"
                && app_bundle
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            {
                return Some(Self::MacApp(app_bundle.to_path_buf()));
            }
            None
        }

        #[cfg(target_os = "windows")]
        {
            let exe = std::env::current_exe().ok()?;
            let name = exe.file_name()?.to_str()?;
            if !name.eq_ignore_ascii_case("blick.exe") {
                return None;
            }
            let dir = exe.parent()?;
            if can_write_dir(dir) {
                Some(Self::WindowsPortable(exe))
            } else {
                // Never stage an elevated MSI inside a shared `%TEMP%` directory.
                let cache_base = dirs::cache_dir().or_else(dirs::data_local_dir)?;
                let staging_msi = cache_base
                    .join("Blick")
                    .join("updates")
                    .join(format!(
                        "Blick-update-{}-{}.msi",
                        std::process::id(),
                        uuid::Uuid::new_v4().simple()
                    ));
                Some(Self::WindowsMsi { exe, staging_msi })
            }
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            None
        }
    }

    pub fn asset_name(&self, release: &ReleaseInfo) -> String {
        let ver = release.asset_version();
        match self {
            Self::MacApp(_) => format!("Blick-{ver}-macos-arm64.app.zip"),
            Self::WindowsPortable(_) => format!("Blick-{ver}-windows-x86_64.zip"),
            Self::WindowsMsi { .. } => format!("Blick-{ver}-windows-x86_64.msi"),
        }
    }

    pub fn mode_description(&self) -> &'static str {
        match self {
            Self::MacApp(_) => {
                "In-app updates enabled (macOS app bundle · Ed25519 + SHA-256 verified)"
            }
            Self::WindowsPortable(_) => {
                "In-app updates enabled (Windows portable · Ed25519 + SHA-256 verified)"
            }
            Self::WindowsMsi { .. } => {
                "In-app updates enabled (Windows MSI installer · Ed25519 + SHA-256 verified)"
            }
        }
    }

    /// Clean up leftover `.old` or staged `.msi` artifacts from a previous self-update.
    pub fn cleanup_previous_update(&self) {
        match self {
            Self::MacApp(app) => {
                if let Some(parent) = app.parent()
                    && let Some(app_name) = app.file_name().and_then(|n| n.to_str())
                    && let Ok(entries) = fs::read_dir(parent)
                {
                    let old_prefix = format!(".{app_name}.old");
                    let update_prefix = format!(".{app_name}.update");
                    for entry in entries.flatten() {
                        let fname = entry.file_name();
                        let name = fname.to_string_lossy();
                        if !name.starts_with(&old_prefix) && !name.starts_with(&update_prefix) {
                            continue;
                        }
                        let path = entry.path();
                        let Ok(meta) = fs::symlink_metadata(&path) else {
                            continue;
                        };
                        if meta.file_type().is_symlink() {
                            continue;
                        }
                        if meta.is_dir() {
                            let _ = fs::remove_dir_all(&path);
                        } else {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
            }
            Self::WindowsPortable(exe) => {
                if let Ok(old_exe) = sibling_hidden(exe, "old") {
                    let _ = fs::remove_file(old_exe);
                }
                if let Ok(new_exe) = sibling_hidden(exe, "new") {
                    let _ = fs::remove_file(new_exe);
                }
            }
            Self::WindowsMsi { staging_msi, .. } => {
                if let Some(dir) = staging_msi.parent()
                    && let Ok(entries) = fs::read_dir(dir)
                {
                    for entry in entries.flatten() {
                        let fname = entry.file_name();
                        let name = fname.to_string_lossy();
                        if !name.starts_with("Blick-update-") || !name.ends_with(".msi") {
                            continue;
                        }
                        let path = entry.path();
                        if let Ok(meta) = fs::symlink_metadata(&path)
                            && !meta.file_type().is_symlink()
                            && meta.is_file()
                        {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
            }
        }
    }

    fn install_verified_package(&self, release: &ReleaseInfo, bytes: &[u8]) -> Result<(), String> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacApp(app) => install_mac_app(app, release, bytes),
            #[cfg(not(target_os = "macos"))]
            Self::MacApp(_) => {
                let _ = (release, bytes);
                Err("macOS app bundle updates are only supported on macOS".to_string())
            }
            #[cfg(target_os = "windows")]
            Self::WindowsPortable(exe) => {
                let _ = release;
                install_windows_portable_zip(exe, bytes)
            }
            #[cfg(not(target_os = "windows"))]
            Self::WindowsPortable(_) => {
                let _ = (release, bytes);
                Err("Windows portable updates are only supported on Windows".to_string())
            }
            Self::WindowsMsi { staging_msi, .. } => {
                let _ = release;
                stage_windows_msi(staging_msi, bytes)
            }
        }
    }
}

/// Human-readable description of the detected update install mode for `channel`.
pub fn install_mode_label(channel: UpdateChannel) -> &'static str {
    if !can_self_install_for_channel(channel) {
        return "Manual installer mode (opens signed release page)";
    }
    InstallTarget::detect()
        .map(|t| t.mode_description())
        .unwrap_or("Manual installer mode (opens signed release page)")
}

/// Relaunch the newly installed Blick binary/app bundle (or kick off a staged Windows MSI upgrade).
/// Caller should call `cx.quit()` right after.
pub fn relaunch_installed_app(target: &InstallTarget) -> Result<(), String> {
    match target {
        #[cfg(target_os = "macos")]
        InstallTarget::MacApp(app) => {
            Command::new("/usr/bin/open")
                .arg("-n")
                .arg(app)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed to relaunch Blick.app: {e}"))?;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        InstallTarget::MacApp(_) => Err("macOS relaunch is only supported on macOS".to_string()),
        #[cfg(target_os = "windows")]
        InstallTarget::WindowsPortable(exe) => {
            Command::new(exe)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed to relaunch blick.exe: {e}"))?;
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        InstallTarget::WindowsPortable(_) => {
            Err("Windows relaunch is only supported on Windows".to_string())
        }
        InstallTarget::WindowsMsi { exe, staging_msi } => {
            launch_windows_msi_upgrade(exe, staging_msi)
        }
    }
}

/// Strictly validate an HTTPS download/API URL against allowlisted GitHub hosts.
pub fn validate_download_url(url: &str) -> Result<(), String> {
    if url.is_empty() || url.len() > 4096 {
        return Err("refusing empty or oversized update URL".to_string());
    }
    if url.bytes().any(|b| {
        !(0x21..=0x7E).contains(&b)
            || matches!(b, b'\\' | b'"' | b'\'' | b'<' | b'>' | b'`' | b'^' | b'|')
    }) {
        return Err("refusing update URL containing unsafe characters".to_string());
    }
    let uri: ureq::http::Uri = url
        .parse()
        .map_err(|e| format!("malformed update URL: {e}"))?;
    if uri.scheme_str() != Some("https") {
        return Err("refusing non-HTTPS update URL".to_string());
    }
    let authority = uri
        .authority()
        .ok_or_else(|| "refusing update URL without authority".to_string())?;
    if authority.as_str().contains('@') {
        return Err("refusing update URL with userinfo".to_string());
    }
    if let Some(port) = authority.port_u16()
        && port != 443
    {
        return Err(format!("refusing update URL with non-standard port {port}"));
    }
    let host = authority.host().to_ascii_lowercase();
    if ALLOWED_DOWNLOAD_HOSTS.contains(&host.as_str()) {
        Ok(())
    } else {
        Err(format!("refusing update download from untrusted host '{host}'"))
    }
}

/// Strictly validate a browser-openable release page URL (must point to this repo's GitHub
/// Releases pages with safe path characters and no query string).
pub fn validate_release_page_url(url: &str) -> Result<(), String> {
    validate_download_url(url)?;
    let uri: ureq::http::Uri = url
        .parse()
        .map_err(|e| format!("malformed release URL: {e}"))?;
    let host = uri
        .authority()
        .map(|a| a.host().to_ascii_lowercase())
        .unwrap_or_default();
    if host != "github.com" {
        return Err("refusing release page URL outside github.com".to_string());
    }
    if uri.query().is_some() {
        return Err("refusing release page URL with query parameters".to_string());
    }
    let expected_prefix = format!("/{REPOSITORY}/releases/");
    let path = uri.path();
    if !path.starts_with(&expected_prefix)
        || path.contains("..")
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        return Err(format!("refusing unexpected release page path '{path}'"));
    }
    Ok(())
}

/// Open a validated GitHub release URL in the default browser.
pub fn open_release_url(url: &str, cx: &mut gpui::App) {
    if validate_release_page_url(url).is_ok() {
        cx.open_url(url);
    }
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(300)))
        .user_agent(format!("Blick/{}", current_semver()))
        .build()
        .into()
}

fn resolve_redirect_url(current_url: &str, location: &str) -> Result<String, String> {
    let loc = location.trim();
    if loc.starts_with("https://") {
        return Ok(loc.to_string());
    }
    if loc.starts_with('/') && !loc.starts_with("//") {
        let base: ureq::http::Uri = current_url
            .parse()
            .map_err(|e| format!("invalid base URL: {e}"))?;
        let authority = base
            .authority()
            .ok_or_else(|| "base URL missing authority".to_string())?
            .as_str();
        return Ok(format!("https://{authority}{loc}"));
    }
    Err("refusing non-HTTPS or scheme-relative redirect target".to_string())
}

fn http_get_following_allowlisted_redirects(
    agent: &ureq::Agent,
    initial_url: &str,
    if_none_match: Option<&str>,
    send_github_api_headers: bool,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut current_url = initial_url.to_string();
    for hop in 0..=MAX_REDIRECTS {
        validate_download_url(&current_url)?;
        let mut req = agent.get(&current_url);
        if hop == 0 {
            if send_github_api_headers {
                req = req
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28");
            }
            if let Some(etag) = if_none_match {
                req = req.header("If-None-Match", etag);
            }
        }
        let response = req
            .call()
            .map_err(|e| format!("network error contacting GitHub Releases: {e}"))?;

        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err("too many redirects while downloading update".to_string());
            }
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "redirect response missing Location header".to_string())?;
            current_url = resolve_redirect_url(&current_url, location)?;
            continue;
        }
        return Ok(response);
    }
    Err("too many redirects while downloading update".to_string())
}

fn read_bounded_response(
    response: ureq::http::Response<ureq::Body>,
    max_bytes: usize,
    mut on_progress: impl FnMut(usize, Option<usize>),
) -> Result<Vec<u8>, String> {
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("GitHub Releases returned HTTP {status}"));
    }

    let total_len = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok());
    if let Some(total) = total_len
        && total > max_bytes
    {
        return Err(format!("download size ({total} bytes) exceeds limit"));
    }

    let mut reader = response.into_body().into_reader();
    let mut out = Vec::with_capacity(total_len.unwrap_or(16 * 1024).min(max_bytes));
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("failed reading update stream: {e}"))?;
        if n == 0 {
            break;
        }
        if out.len() + n > max_bytes {
            return Err("update payload exceeded maximum allowed size".to_string());
        }
        out.extend_from_slice(&buf[..n]);
        on_progress(out.len(), total_len);
    }
    Ok(out)
}

fn http_get_bounded(
    agent: &ureq::Agent,
    url: &str,
    max_bytes: usize,
    on_progress: impl FnMut(usize, Option<usize>),
) -> Result<Vec<u8>, String> {
    let response = http_get_following_allowlisted_redirects(agent, url, None, false)?;
    read_bounded_response(response, max_bytes, on_progress)
}

/// Validate and normalize an RFC 9110 §8.8.3 `ETag` header value (`"..."` or `W/"..."`).
fn sanitize_etag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ETAG_BYTES {
        return None;
    }
    let quoted = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
    if !inner.bytes().all(|b| b == 0x21 || (0x23..=0x7E).contains(&b)) {
        return None;
    }
    Some(trimmed.to_string())
}

#[derive(Default)]
struct FeedCache {
    etag: Option<String>,
    releases: Vec<ReleaseInfo>,
}

fn feed_cache() -> &'static Mutex<FeedCache> {
    static CACHE: OnceLock<Mutex<FeedCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(FeedCache::default()))
}

enum ConditionalResponse {
    NotModified,
    Ok {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

fn http_get_conditional(
    agent: &ureq::Agent,
    url: &str,
    etag: Option<&str>,
    max_bytes: usize,
) -> Result<ConditionalResponse, String> {
    let response = http_get_following_allowlisted_redirects(agent, url, etag, true)?;
    if response.status().as_u16() == 304 {
        return Ok(ConditionalResponse::NotModified);
    }
    let new_etag = response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .and_then(sanitize_etag);
    let bytes = read_bounded_response(response, max_bytes, |_, _| {})?;
    Ok(ConditionalResponse::Ok {
        bytes,
        etag: new_etag,
    })
}

/// Select the best candidate release for `channel`.
pub fn select_release_for_channel(
    releases: &[ReleaseInfo],
    channel: UpdateChannel,
) -> Option<ReleaseInfo> {
    let stable = releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease && parse_semver_tag(&r.tag_name).is_some())
        .max_by_key(|r| semver_tuple(&r.asset_version()))
        .cloned();

    if channel == UpdateChannel::Stable {
        return stable;
    }

    let nightlies: Vec<&ReleaseInfo> = releases
        .iter()
        .filter(|r| !r.draft && r.is_nightly())
        .collect();
    if !nightlies.is_empty() {
        return nightlies
            .into_iter()
            .filter_map(|r| {
                let (order, _) = parse_nightly_tag(&r.tag_name, &r.target_commitish)?;
                Some((order, r))
            })
            .max_by(|(a, _), (b, _)| a.cmp(b))
            .map(|(_, r)| r.clone());
    }
    stable
}

/// Query GitHub Releases for an update on `channel`.
pub fn check_for_update(channel: UpdateChannel) -> Result<Option<ReleaseInfo>, String> {
    let agent = http_agent();
    let url = format!("https://api.github.com/repos/{REPOSITORY}/releases?per_page=30");
    let cached_etag = feed_cache().lock().ok().and_then(|c| c.etag.clone());

    let releases = match http_get_conditional(&agent, &url, cached_etag.as_deref(), MAX_FEED_BYTES)?
    {
        ConditionalResponse::NotModified => feed_cache()
            .lock()
            .map_err(|_| "feed cache poisoned".to_string())?
            .releases
            .clone(),
        ConditionalResponse::Ok {
            bytes: body,
            etag: new_etag,
        } => {
            let parsed: Vec<ReleaseInfo> = serde_json::from_slice(&body)
                .map_err(|e| format!("failed to parse GitHub Releases JSON: {e}"))?;
            if let Ok(mut cache) = feed_cache().lock() {
                cache.etag = new_etag;
                cache.releases = parsed.clone();
            }
            parsed
        }
    };

    let candidate = select_release_for_channel(&releases, channel);
    let running_semver = current_semver();
    let running_nightly = current_nightly_commit();
    Ok(candidate.filter(|r| r.is_update_for(running_semver, running_nightly, channel)))
}

/// Parse `SHA256SUMS.txt` (`<64-hex>  <filename>`) and return the expected lowercase hex digest.
pub fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Result<String, String> {
    for raw_line in sums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(file)) = (parts.next(), parts.next()) else {
            continue;
        };
        if file.trim_start_matches('*') == asset_name {
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("malformed SHA-256 digest for {asset_name}"));
            }
            return Ok(hash.to_ascii_lowercase());
        }
    }
    Err(format!("SHA256SUMS.txt does not list {asset_name}"))
}

/// Parse the signed `# blick-meta: channel=nightly seq=<u64>` header from `SHA256SUMS.txt`.
pub fn parse_nightly_seq(sums_text: &str) -> Option<u64> {
    for raw_line in sums_text.lines() {
        let Some(rest) = raw_line.trim().strip_prefix("# blick-meta:") else {
            continue;
        };
        let mut is_nightly = false;
        let mut seq = None;
        for token in rest.split_whitespace() {
            if token == "channel=nightly" {
                is_nightly = true;
            } else if let Some(v) = token.strip_prefix("seq=") {
                seq = v.parse::<u64>().ok().filter(|&n| n > 0);
            }
        }
        if is_nightly {
            return seq;
        }
    }
    None
}

/// Enforce monotonic anti-rollback policy using the Ed25519-signed `SHA256SUMS.txt` metadata
/// and compiled-in version/sequence numbers before downloading or installing an update.
fn verify_anti_rollback(
    release: &ReleaseInfo,
    sums_text: &str,
    running_semver: &str,
    running_nightly_commit: Option<&str>,
    running_nightly_seq: Option<u64>,
) -> Result<(), String> {
    if release.is_nightly() {
        // Always require signed monotonic build sequence metadata on nightly updates — even when
        // switching from Stable (`running_nightly_seq == None`) — so ancient pre-metadata nightly
        // artifacts cannot be replayed.
        let signed_seq = parse_nightly_seq(sums_text).ok_or_else(|| {
            "refusing nightly update: signed SHA256SUMS.txt is missing monotonic build sequence metadata"
                .to_string()
        })?;
        if let Some(running_seq) = running_nightly_seq
            && signed_seq <= running_seq
        {
            return Err(format!(
                "refusing nightly rollback (signed build seq {signed_seq} <= running seq {running_seq})"
            ));
        }
    } else {
        let candidate_ver = release.asset_version();
        let allow = if running_nightly_commit.is_some() {
            semver_tuple(&candidate_ver) >= semver_tuple(running_semver)
        } else {
            is_newer_semver(&candidate_ver, running_semver)
        };
        if !allow {
            return Err(format!(
                "refusing stable downgrade to {candidate_ver} (running {running_semver})"
            ));
        }
    }
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Download `release`, verify Ed25519 signature + anti-rollback metadata + SHA-256, and install.
pub fn download_and_install(
    release: &ReleaseInfo,
    target: &InstallTarget,
    mut on_progress: impl FnMut(f32),
) -> Result<(), String> {
    let (namespace, allowed_keys) = signing_policy_for(release);
    if allowed_keys.is_empty() {
        return Err(format!(
            "in-app updates are disabled: no trusted signing keys configured for namespace '{namespace}'"
        ));
    }

    let asset_name = target.asset_name(release);
    let pkg_asset = release
        .find_asset(&asset_name)
        .ok_or_else(|| format!("release {} does not contain {asset_name}", release.tag_name))?;
    let sums_asset = release
        .find_asset("SHA256SUMS.txt")
        .ok_or_else(|| format!("release {} is missing SHA256SUMS.txt", release.tag_name))?;
    let sig_asset = release.find_asset("SHA256SUMS.sig").ok_or_else(|| {
        format!(
            "release {} is missing Ed25519 signature SHA256SUMS.sig",
            release.tag_name
        )
    })?;

    let agent = http_agent();
    on_progress(0.03);

    let sums_bytes = http_get_bounded(
        &agent,
        &sums_asset.browser_download_url,
        MAX_SUMS_BYTES,
        |_, _| {},
    )?;
    let sig_bytes = http_get_bounded(
        &agent,
        &sig_asset.browser_download_url,
        MAX_SIG_BYTES,
        |_, _| {},
    )?;
    verify_checksums_signature(&sums_bytes, &sig_bytes, namespace, allowed_keys)?;

    let sums_text =
        std::str::from_utf8(&sums_bytes).map_err(|_| "SHA256SUMS.txt is not UTF-8".to_string())?;
    verify_anti_rollback(
        release,
        sums_text,
        current_semver(),
        current_nightly_commit(),
        current_nightly_build_seq(),
    )?;
    let expected_hash = parse_sha256_for_asset(sums_text, &asset_name)?;

    let pkg_bytes = http_get_bounded(
        &agent,
        &pkg_asset.browser_download_url,
        MAX_PACKAGE_BYTES,
        |done, total| {
            let pct = match total {
                Some(t) if t > 0 => 0.05 + 0.85 * (done as f32 / t as f32).clamp(0.0, 1.0),
                _ => 0.30,
            };
            on_progress(pct);
        },
    )?;

    on_progress(0.92);
    let actual_hash = sha256_hex(&pkg_bytes);
    if actual_hash != expected_hash {
        return Err(format!(
            "SHA-256 mismatch for {asset_name} (expected {expected_hash}, got {actual_hash})"
        ));
    }

    on_progress(0.96);
    target.install_verified_package(release, &pkg_bytes)?;
    on_progress(1.0);
    Ok(())
}

fn sibling_hidden(path: &Path, suffix: &str) -> Result<PathBuf, String> {
    let name = path.file_name().ok_or("path has no filename")?;
    let parent = path.parent().ok_or("path has no parent directory")?;
    Ok(parent.join(format!(".{}.{suffix}", name.to_string_lossy())))
}

#[cfg(target_os = "windows")]
fn can_write_dir(dir: &Path) -> bool {
    let probe = dir.join(format!(".blick-update-probe-{}", std::process::id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if let Ok(meta) = fs::symlink_metadata(parent)
            && (meta.file_type().is_symlink() || !meta.file_type().is_dir())
        {
            return Err("refusing symlinked or non-directory update parent path".to_string());
        }
        fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to overwrite symlink at {}", path.display()));
    }
    let _ = fs::remove_file(path);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("failed creating {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("failed writing {}: {e}", path.display()))?;
    let _ = file.sync_all();
    Ok(())
}

/// Extract the top-level (`<dict>` depth == 1) `<string>` value for `key` from an XML plist
/// document so nested dictionaries can never spoof `CFBundleIdentifier` or version keys.
#[cfg(any(target_os = "macos", test))]
fn plist_string_value(xml: &str, key: &str) -> Option<String> {
    let mut depth: usize = 0;
    let mut pos: usize = 0;
    let mut want_val = false;
    while pos < xml.len() {
        let rel = xml[pos..].find('<')?;
        let tag_start = pos + rel;
        let rel_end = xml[tag_start..].find('>')?;
        let tag_end = tag_start + rel_end + 1;
        let tag = xml[tag_start..tag_end].trim();
        pos = tag_end;
        if tag.starts_with("<!--") {
            continue;
        }
        if tag == "<dict>" {
            depth += 1;
            want_val = false;
        } else if tag == "</dict>" {
            depth = depth.saturating_sub(1);
            want_val = false;
        } else if depth == 1 && tag == "<key>" {
            let close = xml[pos..].find("</key>")?;
            let found = xml[pos..pos + close].trim();
            pos += close + "</key>".len();
            want_val = found == key;
        } else if depth == 1 && want_val {
            if tag == "<string>" {
                let close = xml[pos..].find("</string>")?;
                let val = xml[pos..pos + close].trim();
                return (!val.is_empty()).then(|| val.to_string());
            }
            want_val = false;
        }
    }
    None
}

#[cfg(any(target_os = "macos", test))]
fn verify_bundle_plist_xml_with_min_semver(
    xml: &str,
    release: &ReleaseInfo,
    min_nightly_semver: Option<&str>,
) -> Result<(), String> {
    let bundle_id = plist_string_value(xml, "CFBundleIdentifier")
        .ok_or_else(|| "updated Blick.app Info.plist is missing CFBundleIdentifier".to_string())?;
    if bundle_id != EXPECTED_BUNDLE_ID {
        return Err(format!(
            "updated Blick.app has unexpected CFBundleIdentifier {bundle_id:?} (expected {EXPECTED_BUNDLE_ID:?})"
        ));
    }
    if let Some(exec) = plist_string_value(xml, "CFBundleExecutable")
        && exec != "blick-app"
    {
        return Err(format!(
            "updated Blick.app has unexpected CFBundleExecutable {exec:?}"
        ));
    }

    let plist_commit =
        plist_string_value(xml, "BlickNightlyCommit").and_then(|raw| short_sha(&raw));

    if release.is_nightly() {
        let expected_commit = release
            .nightly_short_sha()
            .ok_or_else(|| "nightly release is missing a valid commit SHA".to_string())?;
        if release.tag_name.starts_with("nightly-") {
            let actual = plist_commit.ok_or_else(|| {
                "updated nightly Blick.app Info.plist is missing BlickNightlyCommit".to_string()
            })?;
            if actual != expected_commit {
                return Err(format!(
                    "updated nightly Blick.app commit mismatch (expected {expected_commit}, got {actual})"
                ));
            }
        } else if let Some(actual) = plist_commit
            && actual != expected_commit
        {
            return Err(format!(
                "updated nightly Blick.app commit mismatch (expected {expected_commit}, got {actual})"
            ));
        }
        if let (Some(min_ver), Some(actual_ver)) = (
            min_nightly_semver,
            plist_string_value(xml, "CFBundleShortVersionString"),
        ) && semver_tuple(&actual_ver) < semver_tuple(min_ver)
        {
            return Err(format!(
                "refusing nightly bundle downgrade to base version {actual_ver} (running {min_ver})"
            ));
        }
    } else {
        if plist_commit.is_some() {
            return Err(
                "expected a stable Blick.app bundle, but Info.plist carries BlickNightlyCommit"
                    .to_string(),
            );
        }
        let expected_ver = release.asset_version();
        let actual_ver = plist_string_value(xml, "CFBundleShortVersionString").ok_or_else(|| {
            "updated Blick.app Info.plist is missing CFBundleShortVersionString".to_string()
        })?;
        if actual_ver != expected_ver {
            return Err(format!(
                "updated Blick.app version mismatch (expected {expected_ver}, got {actual_ver})"
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_macos_bundle_identity(app: &Path, release: &ReleaseInfo) -> Result<(), String> {
    let plist_path = app.join("Contents").join("Info.plist");
    let plist_meta = fs::symlink_metadata(&plist_path)
        .map_err(|e| format!("missing {}: {e}", plist_path.display()))?;
    if plist_meta.file_type().is_symlink() || !plist_meta.file_type().is_file() {
        return Err("updated Blick.app Info.plist is a symlink or non-regular file".to_string());
    }
    let bin_path = app.join("Contents").join("MacOS").join("blick-app");
    let bin_meta = fs::symlink_metadata(&bin_path)
        .map_err(|e| format!("missing {}: {e}", bin_path.display()))?;
    if bin_meta.file_type().is_symlink() || !bin_meta.file_type().is_file() {
        return Err("updated Blick.app binary is a symlink or non-regular file".to_string());
    }
    let plist_out = Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-"])
        .arg(&plist_path)
        .output()
        .map_err(|e| format!("plutil failed: {e}"))?;
    if !plist_out.status.success() {
        return Err("failed reading updated Info.plist".to_string());
    }
    let xml =
        String::from_utf8(plist_out.stdout).map_err(|_| "Info.plist not UTF-8".to_string())?;
    verify_bundle_plist_xml_with_min_semver(&xml, release, Some(current_semver()))
}

#[cfg(target_os = "macos")]
fn validate_mac_app_zip(zip_bytes: &[u8]) -> Result<(), String> {
    const MAX_ENTRIES: usize = 512;
    const MAX_UNCOMPRESSED: u64 = 512 * 1024 * 1024;
    let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|e| format!("invalid macOS update zip archive: {e}"))?;
    if archive.is_empty() || archive.len() > MAX_ENTRIES {
        return Err(format!("unexpected zip entry count: {}", archive.len()));
    }
    let mut total: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("corrupt zip entry: {e}"))?;
        if entry.is_symlink() {
            return Err("refusing symlink inside update zip".to_string());
        }
        let Some(enclosed) = entry.enclosed_name() else {
            return Err("refusing unsafe path inside update zip".to_string());
        };
        if enclosed.components().next()
            != Some(std::path::Component::Normal(std::ffi::OsStr::new("Blick.app")))
        {
            return Err("refusing zip entry outside Blick.app/".to_string());
        }
        total = total.saturating_add(entry.size());
        if total > MAX_UNCOMPRESSED {
            return Err("update archive exceeds 512 MiB limit".to_string());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn install_mac_app(app: &Path, release: &ReleaseInfo, zip_bytes: &[u8]) -> Result<(), String> {
    validate_mac_app_zip(zip_bytes)?;

    let nonce = format!("update-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let staging = sibling_hidden(app, &nonce)?;
    let old = sibling_hidden(app, &format!("old-{nonce}"))?;
    let archive = sibling_hidden(app, &format!("{nonce}.zip"))?;

    let _ = fs::remove_dir_all(&staging);
    if let Ok(m) = fs::symlink_metadata(&old)
        && !m.file_type().is_symlink()
    {
        let _ = fs::remove_dir_all(&old);
    }
    let _ = fs::remove_file(&archive);

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .map_err(|e| format!("failed creating update staging dir: {e}"))?;
    }

    write_private_file(&archive, zip_bytes)?;

    let unpack = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&archive)
        .arg(&staging)
        .status()
        .map_err(|e| format!("failed running ditto: {e}"))?;
    let _ = fs::remove_file(&archive);
    if !unpack.success() {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("ditto failed to unpack update ({unpack})"));
    }

    let new_app = staging.join("Blick.app");
    let new_app_ok = fs::symlink_metadata(&new_app)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        .unwrap_or(false);
    if !new_app_ok {
        let _ = fs::remove_dir_all(&staging);
        return Err("update archive did not contain a real Blick.app bundle".to_string());
    }

    let verify = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&new_app)
        .status()
        .map_err(|e| format!("codesign verify failed: {e}"))?;
    if !verify.success() {
        let _ = fs::remove_dir_all(&staging);
        return Err("updated Blick.app failed codesign verification".to_string());
    }

    if let Err(err) = verify_macos_bundle_identity(&new_app, release) {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    // Remove quarantine attribute on the freshly extracted bundle so macOS launches smoothly.
    let _ = Command::new("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&new_app)
        .status();

    // Move the currently running bundle aside and place the verified new bundle atomically.
    // Leave `&old` intact until the relaunched process cleans it up on next startup so the
    // running binary never loses its on-disk bundle resources before exiting.
    fs::rename(app, &old).map_err(|e| format!("failed moving current Blick.app aside: {e}"))?;
    if let Err(err) = fs::rename(&new_app, app) {
        let _ = fs::rename(&old, app);
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("failed installing updated Blick.app: {err}"));
    }
    let _ = fs::remove_dir_all(&staging);
    Ok(())
}

#[cfg(target_os = "windows")]
fn install_windows_portable_zip(exe: &Path, zip_bytes: &[u8]) -> Result<(), String> {
    const ALLOWLIST: &[&str] = &["blick.exe", "README.md", "LICENSE"];
    const MAX_ENTRIES: usize = 512;
    let dir = exe.parent().ok_or("executable has no parent directory")?;
    let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|e| format!("invalid Windows update zip: {e}"))?;
    if archive.is_empty() || archive.len() > MAX_ENTRIES {
        return Err(format!("unexpected Windows update zip entry count: {}", archive.len()));
    }

    let mut extracted: Vec<(&'static str, Vec<u8>)> = Vec::new();
    let mut total_bytes: usize = 0;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("corrupt zip entry: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        if entry.is_symlink() {
            return Err("refusing symlink in Windows update archive".to_string());
        }
        let Some(enclosed) = entry.enclosed_name() else {
            return Err("refusing unsafe path inside Windows update archive".to_string());
        };
        let raw_name = enclosed.to_string_lossy().into_owned();
        let Some(&allowed) = ALLOWLIST
            .iter()
            .find(|&&ok| ok.eq_ignore_ascii_case(&raw_name))
        else {
            continue;
        };
        if extracted.iter().any(|(seen, _)| *seen == allowed) {
            return Err(format!("refusing duplicate {allowed} entry in Windows update archive"));
        }
        let remaining = MAX_PACKAGE_BYTES.saturating_sub(total_bytes);
        let mut buf = Vec::new();
        entry
            .take((remaining + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed reading {allowed}: {e}"))?;
        if buf.len() > remaining {
            return Err("Windows update archive exceeded size limit".to_string());
        }
        total_bytes = total_bytes.saturating_add(buf.len());
        extracted.push((allowed, buf));
    }

    if !extracted.iter().any(|(name, _)| *name == "blick.exe") {
        return Err("Windows update archive did not contain blick.exe".to_string());
    }

    let old_exe = sibling_hidden(exe, "old")?;
    let _ = fs::remove_file(&old_exe);

    for (name, data) in &extracted {
        let dest = dir.join(name);
        let tmp = dir.join(format!(".{name}.new"));
        write_private_file(&tmp, data)?;
        if *name == "blick.exe" {
            fs::rename(exe, &old_exe)
                .map_err(|e| format!("failed moving running blick.exe aside: {e}"))?;
            if let Err(err) = fs::rename(&tmp, &dest) {
                let _ = fs::rename(&old_exe, exe);
                let _ = fs::remove_file(&tmp);
                return Err(format!("failed placing updated blick.exe: {err}"));
            }
        } else {
            if let Ok(meta) = fs::symlink_metadata(&dest)
                && meta.file_type().is_symlink()
            {
                let _ = fs::remove_file(&tmp);
                return Err(format!("refusing to overwrite symlink at {}", dest.display()));
            }
            let _ = fs::remove_file(&dest);
            if let Err(err) = fs::rename(&tmp, &dest) {
                let _ = fs::remove_file(&tmp);
                return Err(format!("failed placing {name}: {err}"));
            }
        }
    }
    Ok(())
}

static STAGED_MSI_SHA256: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn stage_windows_msi(staging_msi: &Path, msi_bytes: &[u8]) -> Result<(), String> {
    write_private_file(staging_msi, msi_bytes)?;
    let digest = sha256_hex(msi_bytes);
    if let Ok(mut guard) = STAGED_MSI_SHA256.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some(digest);
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn launch_windows_msi_upgrade(exe: &Path, staging_msi: &Path) -> Result<(), String> {
    let expected_sha256 = STAGED_MSI_SHA256
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| {
            "staged MSI SHA-256 digest missing; refusing unverified MSI launch".to_string()
        })?;

    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let powershell_exe = system_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");

    let staging_msi_str = staging_msi.to_string_lossy();
    if staging_msi_str.contains('"') || staging_msi_str.contains('\0') {
        return Err("staged MSI path contains disallowed characters".to_string());
    }

    // Wait for this process to exit, lock the staged MSI read-only (FileShare.Read),
    // re-verify its SHA-256 digest before elevation, run msiexec /passive, and relaunch Blick.
    const UPGRADE_SCRIPT: &str = "\
        $ErrorActionPreference='Stop'; \
        $fs = $null; \
        try { \
            try { Wait-Process -Id ([int]$env:BLICK_UPDATE_PID) -Timeout 30 } catch {}; \
            $fs = [System.IO.File]::Open($env:BLICK_UPDATE_MSI, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::Read); \
            $sha = [System.Security.Cryptography.SHA256]::Create(); \
            try { $hashBytes = $sha.ComputeHash($fs) } finally { $sha.Dispose() }; \
            $actual = ([System.BitConverter]::ToString($hashBytes) -replace '-','').ToLowerInvariant(); \
            if ($actual -ne $env:BLICK_UPDATE_SHA256) { exit 2 }; \
            $msiexec = Join-Path $env:SystemRoot 'System32\\msiexec.exe'; \
            $quotedMsi = '\"' + $env:BLICK_UPDATE_MSI + '\"'; \
            $p = Start-Process -FilePath $msiexec -ArgumentList @('/i', $quotedMsi, '/passive', '/norestart', 'INSTALLDESKTOPSHORTCUT=0') -Wait -PassThru; \
            if ($p -and $p.ExitCode -eq 0 -and (Test-Path -LiteralPath $env:BLICK_UPDATE_EXE)) { \
                Start-Process -FilePath $env:BLICK_UPDATE_EXE \
            } \
        } finally { \
            if ($fs) { try { $fs.Dispose() } catch {} }; \
            Remove-Item -LiteralPath $env:BLICK_UPDATE_MSI -Force -ErrorAction SilentlyContinue \
        }";

    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new(&powershell_exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            UPGRADE_SCRIPT,
        ])
        .env("BLICK_UPDATE_PID", std::process::id().to_string())
        .env("BLICK_UPDATE_MSI", staging_msi)
        .env("BLICK_UPDATE_EXE", exe)
        .env("BLICK_UPDATE_SHA256", expected_sha256)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("failed to launch Windows Installer upgrade helper: {e}"))?;
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn launch_windows_msi_upgrade(_exe: &Path, _staging_msi: &Path) -> Result<(), String> {
    Err("Windows MSI upgrades are only supported on Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_release(tag: &str, commit: &str, prerelease: bool) -> ReleaseInfo {
        ReleaseInfo {
            tag_name: tag.to_string(),
            target_commitish: commit.to_string(),
            draft: false,
            prerelease,
            html_url: format!("https://github.com/{REPOSITORY}/releases/tag/{tag}"),
            assets: Vec::new(),
        }
    }

    #[test]
    fn install_targets_select_expected_assets() {
        let nightly = fake_release("nightly-20261226-101500-644d72f", "644d72f5b1b6", true);
        let stable = fake_release("v0.2.0", "main", false);

        let mac = InstallTarget::MacApp(PathBuf::from("/Applications/Blick.app"));
        let port = InstallTarget::WindowsPortable(PathBuf::from(r"C:\Blick\blick.exe"));
        let msi = InstallTarget::WindowsMsi {
            exe: PathBuf::from(r"C:\Program Files\Blick\blick.exe"),
            staging_msi: PathBuf::from(r"C:\Users\u\AppData\Local\Blick\updates\Blick.msi"),
        };

        assert_eq!(mac.asset_name(&nightly), "Blick-nightly-644d72f-macos-arm64.app.zip");
        assert_eq!(port.asset_name(&nightly), "Blick-nightly-644d72f-windows-x86_64.zip");
        assert_eq!(msi.asset_name(&nightly), "Blick-nightly-644d72f-windows-x86_64.msi");
        assert_eq!(mac.asset_name(&stable), "Blick-0.2.0-macos-arm64.app.zip");
        assert_eq!(port.asset_name(&stable), "Blick-0.2.0-windows-x86_64.zip");
        assert_eq!(msi.asset_name(&stable), "Blick-0.2.0-windows-x86_64.msi");
    }

    #[test]
    fn parses_nightly_tag_and_compares_channels() {
        let (order, sha) = parse_nightly_tag("nightly-20261225-214443-3f9f582", "").unwrap();
        assert_eq!(order, "1-20261225-214443");
        assert_eq!(sha, "3f9f582");

        let rel = fake_release("nightly-20261225-214443-3f9f582", "3f9f5829caf5", true);
        assert!(rel.is_update_for("0.1.0", Some("0c11c0a"), UpdateChannel::Nightly));
        assert!(!rel.is_update_for("0.1.0", Some("3f9f582"), UpdateChannel::Nightly));
        assert!(!rel.is_update_for("0.1.0", Some("0c11c0a"), UpdateChannel::Stable));
    }

    #[test]
    fn parses_sha256_sums_and_enforces_anti_rollback() {
        let sums = "# blick-meta: channel=nightly seq=42\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  Blick-nightly-3f9f582-macos-arm64.app.zip\n";
        assert_eq!(parse_nightly_seq(sums), Some(42));
        assert_eq!(
            parse_sha256_for_asset(sums, "Blick-nightly-3f9f582-macos-arm64.app.zip").unwrap(),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );

        let nightly = fake_release("nightly-20261226-101500-3f9f582", "3f9f582", true);
        assert!(verify_anti_rollback(&nightly, sums, "0.1.0", Some("1111111"), Some(41)).is_ok());
        assert!(verify_anti_rollback(&nightly, sums, "0.1.0", Some("1111111"), Some(42)).is_err());
        assert!(verify_anti_rollback(&nightly, "no-meta-here\n", "0.1.0", None, None).is_err());

        let stable_old = fake_release("v0.1.0", "main", false);
        assert!(verify_anti_rollback(&stable_old, "", "0.2.0", None, None).is_err());
        assert!(verify_anti_rollback(&stable_old, "", "0.1.0", Some("3f9f582"), Some(42)).is_ok());
    }

    #[test]
    fn verifies_ed25519_keys_and_rejects_empty_or_bad_sig() {
        // Compiled-in public keys must parse as valid Ed25519 keys.
        for key in RELEASE_KEYS.iter().chain(NIGHTLY_KEYS.iter()) {
            let pk = key.parse::<ssh_key::PublicKey>().expect("valid ssh-ed25519 key");
            assert!(matches!(pk.algorithm(), ssh_key::Algorithm::Ed25519));
        }

        // Empty allowed_keys must fail closed.
        assert!(verify_checksums_signature(b"data", b"sig", NIGHTLY_SIG_NAMESPACE, &[]).is_err());

        // Roundtrip sign/verify with an ephemeral Ed25519 test key.
        let keypair = ssh_key::PrivateKey::from(ssh_key::private::Ed25519Keypair::from_seed(&[7u8; 32]));
        let pub_str = keypair.public_key().to_openssh().unwrap();
        let payload = b"# blick-meta: channel=nightly seq=99\n";
        let sig = keypair
            .sign(NIGHTLY_SIG_NAMESPACE, ssh_key::HashAlg::Sha512, payload)
            .unwrap();
        let sig_pem = sig.to_pem(ssh_key::LineEnding::LF).unwrap();

        assert!(
            verify_checksums_signature(
                payload,
                sig_pem.as_bytes(),
                NIGHTLY_SIG_NAMESPACE,
                &[pub_str.as_str()]
            )
            .is_ok()
        );
        // Wrong namespace must fail.
        assert!(
            verify_checksums_signature(
                payload,
                sig_pem.as_bytes(),
                RELEASE_SIG_NAMESPACE,
                &[pub_str.as_str()]
            )
            .is_err()
        );
        // Tampered payload must fail.
        assert!(
            verify_checksums_signature(
                b"# blick-meta: channel=nightly seq=100\n",
                sig_pem.as_bytes(),
                NIGHTLY_SIG_NAMESPACE,
                &[pub_str.as_str()]
            )
            .is_err()
        );
    }

    #[test]
    fn validates_urls_redirects_and_etags() {
        assert!(validate_download_url("https://api.github.com/repos/alexvikman/blick/releases").is_ok());
        assert!(validate_download_url("https://objects.githubusercontent.com/pkg.zip").is_ok());
        assert!(validate_download_url("http://github.com/alexvikman/blick").is_err());
        assert!(validate_download_url("https://evil.example.com/pkg.zip").is_err());
        assert!(validate_download_url("https://user@github.com/alexvikman/blick").is_err());
        assert!(validate_download_url("https://github.com:8443/alexvikman/blick").is_err());

        assert!(validate_release_page_url("https://github.com/alexvikman/blick/releases/tag/v0.1.0").is_ok());
        assert!(validate_release_page_url("https://github.com/alexvikman/blick/releases/tag/v0.1.0?x=1").is_err());
        assert!(validate_release_page_url("https://github.com/other/repo/releases/tag/v0.1.0").is_err());

        assert_eq!(sanitize_etag(r#"W/"abc123""#).as_deref(), Some(r#"W/"abc123""#));
        assert!(sanitize_etag("invalid\r\nheader").is_none());
    }

    #[test]
    fn validates_macos_plist_identity_for_nightly_and_stable() {
        let nightly_plist = r#"<plist><dict>
            <key>CFBundleIdentifier</key><string>io.github.alexvikman.blick</string>
            <key>CFBundleExecutable</key><string>blick-app</string>
            <key>CFBundleShortVersionString</key><string>0.1.0</string>
            <key>BlickNightlyCommit</key><string>3f9f582</string>
        </dict></plist>"#;
        let nightly = fake_release("nightly-20261225-214443-3f9f582", "3f9f582", true);
        assert!(verify_bundle_plist_xml_with_min_semver(nightly_plist, &nightly, Some("0.1.0")).is_ok());
        assert!(verify_bundle_plist_xml_with_min_semver(nightly_plist, &nightly, Some("0.2.0")).is_err());

        let stable = fake_release("v0.1.0", "main", false);
        // Nightly plist must be rejected for a stable release.
        assert!(verify_bundle_plist_xml_with_min_semver(nightly_plist, &stable, None).is_err());

        let stable_plist = r#"<plist><dict>
            <key>CFBundleIdentifier</key><string>io.github.alexvikman.blick</string>
            <key>CFBundleExecutable</key><string>blick-app</string>
            <key>CFBundleShortVersionString</key><string>0.1.0</string>
        </dict></plist>"#;
        assert!(verify_bundle_plist_xml_with_min_semver(stable_plist, &stable, None).is_ok());
    }
}
