//! Data models for Blick's encrypted vault (`hosts/`, `groups/`) and plaintext dotfiles.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroize;

/// Canonical OS identifier for per-OS plaintext overrides (`os/<os>.json`).
pub const fn current_os_id() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

/// Current UTC Unix timestamp in milliseconds.
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Preferred modifier remapping when controlling a remote Mac from Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WindowsModifierMap {
    /// Map Windows Super/Win -> macOS Command, Windows Ctrl -> macOS Control, Alt -> Option (1:1 keys).
    #[default]
    SuperToCommand,
    /// Map Windows Ctrl -> macOS Command, and Windows Win -> macOS Control.
    CtrlToCommand,
}

/// Default remote display scaling behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ScalingMode {
    /// Scale smoothly to fit the viewport while preserving aspect ratio.
    #[default]
    Fit,
    /// Render 1:1 native remote pixels.
    Native,
}

/// Remote display mode for Apple `RFB 003.889` Macs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DisplayMode {
    /// Share the Mac's existing display directly (fastest connect, ~90 fps, never locks on disconnect).
    #[default]
    Physical,
    /// Create a Retina virtual display matched to the window with 60 fps High Performance video + audio.
    VirtualHighPerformance,
}

impl DisplayMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Physical => "Physical (Fastest)",
            Self::VirtualHighPerformance => "Virtual Retina + 60 fps",
        }
    }

    pub fn is_virtual_hp(self) -> bool {
        matches!(self, Self::VirtualHighPerformance)
    }
}

/// Preferred video codec for High Performance (`1010` / `0x1c`) hardware video streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum VideoCodecPreference {
    /// Automatically choose HEVC when supported by the local decoder, falling back to H.264.
    #[default]
    Auto,
    /// Prefer HEVC (H.265) when available on this OS (falls back to H.264 if unavailable).
    Hevc,
    /// Always negotiate H.264 (AVC) for maximum compatibility.
    H264,
}

/// Hardware silhouette icon displayed for a saved Mac in the sidebar rail and directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum HostIcon {
    #[default]
    MacMini,
    MacBook,
    MacStudio,
    Server,
}

impl HostIcon {
    pub const ALL: [Self; 4] = [Self::MacMini, Self::MacBook, Self::MacStudio, Self::Server];

    pub fn label(self) -> &'static str {
        match self {
            Self::MacMini => "Mac mini",
            Self::MacBook => "MacBook",
            Self::MacStudio => "Mac Studio",
            Self::Server => "Server",
        }
    }

    pub fn infer_from_name(name: &str, hostname: &str) -> Self {
        let lower = format!("{name} {hostname}").to_ascii_lowercase();
        if lower.contains("book") || lower.contains("mbp") || lower.contains("mba") || lower.contains("laptop") {
            Self::MacBook
        } else if lower.contains("studio") {
            Self::MacStudio
        } else if lower.contains("server") || lower.contains("ci") || lower.contains("build") || lower.contains("rack") {
            Self::Server
        } else {
            Self::MacMini
        }
    }
}

/// Quality preset trading off bandwidth vs sharpness for LAN and VPN connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QualityPreset {
    #[default]
    Auto,
    LanCrisp,
    VpnBalanced,
    LowBandwidth,
}

/// Saved Mac profile stored as an encrypted file (`hosts/<id>.blick`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacHost {
    pub id: Uuid,
    pub name: String,
    /// Primary LAN hostname or IP (e.g. `mac-studio.local` or `192.168.1.40`).
    pub hostname: String,
    /// Optional VPN hostname or IP (e.g. Tailscale / WireGuard address).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_hostname: Option<String>,
    #[serde(default = "default_rfb_port")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Optional Ethernet/Wi-Fi MAC address for Wake-on-LAN (`aa:bb:cc:dd:ee:ff`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
    /// Tunnel RFB over SSH when connecting.
    #[serde(default)]
    pub use_ssh_tunnel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<Uuid>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Optional hardware silhouette icon shown in the sidebar rail and directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<HostIcon>,
    /// Include this Mac in the live Observe thumbnail grid on the Home dashboard.
    #[serde(default)]
    pub pinned_observe: bool,
    /// Prefer High Performance 60 fps hardware video + audio streaming (`1010`) on Apple Silicon Macs.
    #[serde(default)]
    pub high_performance: bool,
    /// Optional per-Mac display mode override (`None` inherits `LocalAppConfig::default_display_mode`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_mode: Option<DisplayMode>,
    /// Use Ask-for-Permission guest access (`DHAskUser` Type 31/32) instead of password auth.
    #[serde(default)]
    pub ask_for_permission: bool,
    /// Pinned SHA-256 fingerprint of this Mac's `RFB 003.889` Security Type `33` RSA host key
    /// (TOFU-pinned on first RSA-SRP connection and verified on subsequent connects).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rsa_host_fingerprint: Option<String>,
    #[serde(default)]
    pub default_quality: QualityPreset,
    #[serde(default)]
    pub default_scaling: ScalingMode,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub deleted: bool,
}

fn default_rfb_port() -> u16 {
    5900
}

fn default_ssh_port() -> u16 {
    22
}

impl MacHost {
    pub fn new(
        name: impl Into<String>,
        hostname: impl Into<String>,
        port: u16,
        username: Option<String>,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            hostname: hostname.into(),
            vpn_hostname: None,
            port,
            username,
            password: None,
            mac_address: None,
            use_ssh_tunnel: false,
            ssh_host: None,
            ssh_port: 22,
            ssh_username: None,
            group_id: None,
            tags: Vec::new(),
            color: None,
            icon: None,
            pinned_observe: false,
            high_performance: false,
            display_mode: None,
            ask_for_permission: false,
            rsa_host_fingerprint: None,
            default_quality: QualityPreset::Auto,
            default_scaling: ScalingMode::Fit,
            notes: String::new(),
            updated_at: now_millis(),
            deleted: false,
        }
    }

    pub fn resolved_display_mode(&self, default: DisplayMode) -> DisplayMode {
        if let Some(mode) = self.display_mode {
            mode
        } else if self.high_performance {
            DisplayMode::VirtualHighPerformance
        } else {
            default
        }
    }

    pub fn resolved_icon(&self) -> HostIcon {
        self.icon
            .unwrap_or_else(|| HostIcon::infer_from_name(&self.name, &self.hostname))
    }

    pub fn display_address(&self, prefer_vpn: bool) -> &str {
        if prefer_vpn
            && let Some(ref vpn) = self.vpn_hostname
            && !vpn.trim().is_empty()
        {
            return vpn.as_str();
        }
        &self.hostname
    }
}

impl fmt::Debug for MacHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacHost")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("hostname", &"[REDACTED]")
            .field("port", &self.port)
            .field("has_password", &self.password.is_some())
            .field("use_ssh_tunnel", &self.use_ssh_tunnel)
            .field("pinned_observe", &self.pinned_observe)
            .field("deleted", &self.deleted)
            .finish()
    }
}

impl Zeroize for MacHost {
    fn zeroize(&mut self) {
        self.name.zeroize();
        self.hostname.zeroize();
        if let Some(ref mut v) = self.vpn_hostname {
            v.zeroize();
        }
        if let Some(ref mut u) = self.username {
            u.zeroize();
        }
        if let Some(ref mut p) = self.password {
            p.zeroize();
        }
        if let Some(ref mut m) = self.mac_address {
            m.zeroize();
        }
        if let Some(ref mut sh) = self.ssh_host {
            sh.zeroize();
        }
        if let Some(ref mut su) = self.ssh_username {
            su.zeroize();
        }
        if let Some(ref mut fp) = self.rsa_host_fingerprint {
            fp.zeroize();
        }
        for t in &mut self.tags {
            t.zeroize();
        }
        self.tags.clear();
        self.notes.zeroize();
    }
}

impl Drop for MacHost {
    fn drop(&mut self) {
        self.zeroize();
    }
}

/// Logical group/folder for organizing saved Macs (`groups/<id>.blick`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGroup {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub deleted: bool,
}

impl HostGroup {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            updated_at: now_millis(),
            deleted: false,
        }
    }
}

/// Active (non-deleted) in-memory snapshot of the unlocked vault.
#[derive(Clone, Default)]
pub struct VaultSnapshot {
    pub hosts: Vec<MacHost>,
    pub groups: Vec<HostGroup>,
}

impl Zeroize for VaultSnapshot {
    fn zeroize(&mut self) {
        for h in &mut self.hosts {
            h.zeroize();
        }
        self.hosts.clear();
    }
}

impl Drop for VaultSnapshot {
    fn drop(&mut self) {
        self.zeroize();
    }
}

/// Non-secret recent connection record stored in `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentHost {
    pub id: Uuid,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
}

/// Per-OS plaintext overrides stored in `<vault_dir>/os/<os>.json` so macOS and Windows
/// never overwrite each other's OS-specific preferences during cloud sync.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OsSettings {
    pub windows_modifier_map: Option<WindowsModifierMap>,
    pub default_scaling: Option<ScalingMode>,
    pub video_codec: Option<VideoCodecPreference>,
}

/// Plaintext local application configuration (`settings.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalAppConfig {
    pub vault_dir: PathBuf,
    pub theme_id: String,
    pub default_scaling: ScalingMode,
    pub default_quality: QualityPreset,
    pub default_display_mode: DisplayMode,
    pub default_hdr: bool,
    pub video_codec: VideoCodecPreference,
    pub windows_modifier_map: WindowsModifierMap,
    pub sync_clipboard: bool,
    pub sidebar_open: bool,
    pub use_keychain_unlock: bool,
    pub update_channel: String,
    pub recent_hosts: Vec<RecentHost>,
}

impl Default for LocalAppConfig {
    fn default() -> Self {
        Self {
            vault_dir: Self::default_vault_dir(),
            theme_id: "system".to_string(),
            default_scaling: ScalingMode::Fit,
            default_quality: QualityPreset::Auto,
            default_display_mode: DisplayMode::Physical,
            default_hdr: false,
            video_codec: VideoCodecPreference::Auto,
            windows_modifier_map: WindowsModifierMap::SuperToCommand,
            sync_clipboard: true,
            sidebar_open: true,
            use_keychain_unlock: true,
            update_channel: "nightly".to_string(),
            recent_hosts: Vec::new(),
        }
    }
}

impl LocalAppConfig {
    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Blick")
    }

    pub fn default_vault_dir() -> PathBuf {
        Self::config_dir().join("vault")
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("settings.json")
    }

    pub fn load() -> Self {
        let mut cfg: Self = read_bounded_regular_file(&Self::config_path(), 256 * 1024)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();

        // Layer per-OS settings file from the sync vault directory if present.
        let os_path = cfg
            .vault_dir
            .join("os")
            .join(format!("{}.json", current_os_id()));
        if let Ok(raw) = read_bounded_regular_file(&os_path, 64 * 1024)
            && let Ok(os_cfg) = serde_json::from_slice::<OsSettings>(&raw)
        {
            if let Some(wm) = os_cfg.windows_modifier_map {
                cfg.windows_modifier_map = wm;
            }
            if let Some(sc) = os_cfg.default_scaling {
                cfg.default_scaling = sc;
            }
            if let Some(vc) = os_cfg.video_codec {
                cfg.video_codec = vc;
            }
        }
        cfg
    }

    pub fn save(&self) -> Result<(), std::io::Error> {
        let dir = Self::config_dir();
        ensure_private_dir(&dir)?;
        let raw = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&Self::config_path(), raw.as_bytes())?;

        // Also mirror per-OS settings cleanly inside `<vault_dir>/os/<os>.json` when vault dir exists.
        if self.vault_dir.exists() {
            let os_dir = self.vault_dir.join("os");
            if ensure_private_dir(&os_dir).is_ok() {
                let os_cfg = OsSettings {
                    windows_modifier_map: Some(self.windows_modifier_map),
                    default_scaling: Some(self.default_scaling),
                    video_codec: Some(self.video_codec),
                };
                if let Ok(os_raw) = serde_json::to_string_pretty(&os_cfg) {
                    let _ = write_atomic(
                        &os_dir.join(format!("{}.json", current_os_id())),
                        os_raw.as_bytes(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Record a recently connected Mac target (keeping up to 12 entries, zero secrets stored).
    pub fn record_recent(&mut self, host: &str, port: u16, username: Option<&str>) {
        let clean_host = host.trim().to_string();
        if clean_host.is_empty() {
            return;
        }
        let clean_user = username
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(ToString::to_string);
        self.recent_hosts
            .retain(|r| !(r.host.eq_ignore_ascii_case(&clean_host) && r.port == port));
        self.recent_hosts.insert(
            0,
            RecentHost {
                id: Uuid::new_v4(),
                name: clean_host.clone(),
                host: clean_host,
                port,
                username: clean_user,
            },
        );
        self.recent_hosts.truncate(12);
    }
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), std::io::Error> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to use symlinked or non-directory path: {}", dir.display()),
            ));
        }
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub(crate) fn read_bounded_regular_file(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, std::io::Error> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to read symlink or non-regular file: {}", path.display()),
        ));
    }
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds maximum allowed size ({max_bytes} bytes)"),
        ));
    }
    fs::read(path)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    use std::io::Write;
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to overwrite symlink: {}", path.display()),
        ));
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}
