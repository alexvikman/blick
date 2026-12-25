//! Local configuration and saved Mac host models for Blick.
//!
//! Phase 2 expands this crate with full Argon2id + XChaCha20-Poly1305 file-per-object
//! encrypted sync storage, live folder watching, and OS keychain integration.

#![forbid(unsafe_code)]

use std::fmt;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroize;

/// Preferred modifier remapping when controlling a remote Mac from Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WindowsModifierMap {
    /// Map Windows Ctrl -> macOS Command, and Windows Alt -> macOS Option (natural copy/paste).
    #[default]
    CtrlToCommand,
    /// Map Windows Super/Win -> macOS Command, and Windows Ctrl -> macOS Control (1:1 keys).
    SuperToCommand,
}

/// Default remote display scaling behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ScalingMode {
    /// Scale smoothly to fit the viewport while preserving aspect ratio.
    #[default]
    Fit,
    /// Render 1:1 native remote pixels (scrollable when larger than the window).
    Native,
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

/// Plaintext local application configuration (`settings.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalAppConfig {
    pub theme_id: String,
    pub default_scaling: ScalingMode,
    pub default_quality: QualityPreset,
    pub windows_modifier_map: WindowsModifierMap,
    pub sync_clipboard: bool,
    pub recent_hosts: Vec<RecentHost>,
}

impl Default for LocalAppConfig {
    fn default() -> Self {
        Self {
            theme_id: "slate".to_string(),
            default_scaling: ScalingMode::Fit,
            default_quality: QualityPreset::Auto,
            windows_modifier_map: WindowsModifierMap::CtrlToCommand,
            sync_clipboard: true,
            recent_hosts: Vec::new(),
        }
    }
}

/// Non-secret recent connection record stored in `settings.json` for quick re-connect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentHost {
    pub id: Uuid,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
}

impl LocalAppConfig {
    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Blick")
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("settings.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<(), std::io::Error> {
        let dir = Self::config_dir();
        fs::create_dir_all(&dir)?;
        let raw = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(Self::config_path(), raw)
    }

    /// Record a recently connected Mac target (keeping up to 12 most recent entries, without secrets).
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

/// Saved Mac profile (used in-memory now and persisted encrypted in Phase 2).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacHostProfile {
    pub id: Uuid,
    pub name: String,
    pub hostname: String,
    pub vpn_hostname: Option<String>,
    pub port: u16,
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    pub mac_address: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub notes: String,
}

impl fmt::Debug for MacHostProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacHostProfile")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("hostname", &"[REDACTED]")
            .field("port", &self.port)
            .field("has_password", &self.password.is_some())
            .finish()
    }
}

impl Zeroize for MacHostProfile {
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
        for tag in &mut self.tags {
            tag.zeroize();
        }
        self.tags.clear();
        self.notes.zeroize();
    }
}

impl Drop for MacHostProfile {
    fn drop(&mut self) {
        self.zeroize();
    }
}
