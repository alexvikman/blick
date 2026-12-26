//! Encrypted syncable vault (`Argon2id` + `XChaCha20-Poly1305`) and local configuration for Blick.

#![forbid(unsafe_code)]

pub mod crypto;
pub mod keychain;
pub mod model;
pub mod store;

use thiserror::Error;

pub use crypto::VaultKey;
pub use model::{
    DisplayMode, HostGroup, HostIcon, LocalAppConfig, MacHost, QualityPreset, RecentHost,
    ScalingMode, VaultSnapshot, VideoCodecPreference, WindowsModifierMap, current_os_id,
    now_millis,
};
pub use store::{VaultStore, start_vault_watcher};

/// Errors produced by vault encryption, storage, keychain, or folder watching.
#[derive(Debug, Error)]
pub enum VaultError {
    #[error("vault is locked")]
    Locked,
    #[error("incorrect vault passphrase")]
    InvalidPassphrase,
    #[error("vault cryptographic error: {0}")]
    Crypto(String),
    #[error("corrupt vault file: {0}")]
    Corrupt(String),
    #[error("OS keychain error: {0}")]
    Keychain(String),
    #[error("vault folder watcher error: {0}")]
    Watch(String),
    #[error("vault I/O error: {0}")]
    Io(#[from] std::io::Error),
}
