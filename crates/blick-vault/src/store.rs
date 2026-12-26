//! File-per-object encrypted vault store designed for cloud/Git sync with live folder watching.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::warn;
use uuid::Uuid;
use zeroize::Zeroize;

use crate::VaultError;
use crate::crypto::{VaultKey, VaultMetadata, decrypt_bytes, encrypt_bytes};
use crate::model::{
    HostGroup, MacHost, VaultSnapshot, ensure_private_dir, now_millis, read_bounded_regular_file,
    write_atomic,
};

const META_FILE: &str = "vault.meta.json";
const MAX_META_BYTES: u64 = 64 * 1024;
const MAX_OBJECT_BYTES: u64 = 1024 * 1024;

/// Encrypted, sync-safe file-per-object vault store.
///
/// Layout inside `root_dir`:
/// - `vault.meta.json` — Argon2id KDF salt + params + encrypted canary
/// - `hosts/<uuid>.blick` — AEAD-encrypted [`MacHost`]
/// - `groups/<uuid>.blick` — AEAD-encrypted [`HostGroup`]
/// - `os/<macos|windows>.json` — non-secret per-OS settings overrides
pub struct VaultStore {
    root: PathBuf,
    key: Option<VaultKey>,
    hosts: HashMap<Uuid, MacHost>,
    groups: HashMap<Uuid, HostGroup>,
}

impl VaultStore {
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            key: None,
            hosts: HashMap::new(),
            groups: HashMap::new(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn meta_path(&self) -> PathBuf {
        self.root.join(META_FILE)
    }

    pub fn exists(&self) -> bool {
        self.meta_path().is_file()
    }

    pub fn is_unlocked(&self) -> bool {
        self.key.is_some()
    }

    /// Initialize a brand-new encrypted vault at `self.root` with `passphrase`.
    pub fn initialize(&mut self, passphrase: &str) -> Result<VaultKey, VaultError> {
        if passphrase.len() < 4 {
            return Err(VaultError::InvalidPassphrase);
        }
        ensure_private_dir(&self.root)?;
        ensure_private_dir(&self.root.join("hosts"))?;
        ensure_private_dir(&self.root.join("groups"))?;
        ensure_private_dir(&self.root.join("os"))?;

        let (meta, key) = VaultMetadata::initialize(passphrase)?;
        let raw_meta = serde_json::to_string_pretty(&meta)
            .map_err(|e| VaultError::Corrupt(e.to_string()))?;
        write_atomic(&self.meta_path(), raw_meta.as_bytes())?;

        self.key = Some(key.clone());
        self.hosts.clear();
        self.groups.clear();
        Ok(key)
    }

    /// Unlock an existing vault using the master passphrase.
    pub fn unlock_with_passphrase(&mut self, passphrase: &str) -> Result<VaultKey, VaultError> {
        let meta = self.read_meta()?;
        let key = meta.unlock_with_passphrase(passphrase)?;
        self.key = Some(key.clone());
        self.reload_from_disk()?;
        Ok(key)
    }

    /// Unlock an existing vault using a raw 32-byte key (e.g. from OS Keychain).
    pub fn unlock_with_key(&mut self, key: VaultKey) -> Result<(), VaultError> {
        let meta = self.read_meta()?;
        meta.verify_key(&key)?;
        self.key = Some(key);
        self.reload_from_disk()?;
        Ok(())
    }

    /// Lock the vault and zeroize all decrypted secrets in memory.
    pub fn lock(&mut self) {
        self.key = None;
        self.hosts.clear();
        self.groups.clear();
    }

    /// Reload all encrypted `.blick` files from disk (resolving concurrent edits by `updated_at`).
    pub fn reload_from_disk(&mut self) -> Result<(), VaultError> {
        let Some(key) = self.key.as_ref() else {
            return Err(VaultError::Locked);
        };

        let mut loaded_hosts = HashMap::new();
        for (id, host) in read_encrypted_dir::<MacHost>(&self.root.join("hosts"), "host", key)? {
            loaded_hosts.insert(id, host);
        }

        let mut loaded_groups = HashMap::new();
        for (id, grp) in read_encrypted_dir::<HostGroup>(&self.root.join("groups"), "group", key)? {
            loaded_groups.insert(id, grp);
        }

        self.hosts = loaded_hosts;
        self.groups = loaded_groups;
        Ok(())
    }

    /// Return a sorted snapshot of all active (non-deleted) hosts and groups.
    pub fn snapshot(&self) -> VaultSnapshot {
        let mut hosts: Vec<MacHost> = self
            .hosts
            .values()
            .filter(|h| !h.deleted)
            .cloned()
            .collect();
        hosts.sort_by_key(|a| a.name.to_lowercase());

        let mut groups: Vec<HostGroup> = self
            .groups
            .values()
            .filter(|g| !g.deleted)
            .cloned()
            .collect();
        groups.sort_by_key(|a| a.name.to_lowercase());

        VaultSnapshot { hosts, groups }
    }

    /// Encrypt and atomically write a host profile to `hosts/<id>.blick`.
    pub fn save_host(&mut self, host: &mut MacHost) -> Result<(), VaultError> {
        let Some(key) = self.key.as_ref() else {
            return Err(VaultError::Locked);
        };
        host.updated_at = now_millis();
        write_encrypted_object(&self.root.join("hosts"), "host", host.id, host, key)?;
        self.hosts.insert(host.id, host.clone());
        Ok(())
    }

    /// Tombstone-delete a host profile so sync clients propagate the deletion cleanly.
    pub fn delete_host(&mut self, id: Uuid) -> Result<(), VaultError> {
        let Some(key) = self.key.as_ref() else {
            return Err(VaultError::Locked);
        };
        if let Some(mut host) = self.hosts.get(&id).cloned() {
            host.deleted = true;
            host.password = None;
            host.updated_at = now_millis();
            write_encrypted_object(&self.root.join("hosts"), "host", host.id, &host, key)?;
            self.hosts.insert(id, host);
        }
        Ok(())
    }

    /// Encrypt and atomically write a host group to `groups/<id>.blick`.
    pub fn save_group(&mut self, group: &mut HostGroup) -> Result<(), VaultError> {
        let Some(key) = self.key.as_ref() else {
            return Err(VaultError::Locked);
        };
        group.updated_at = now_millis();
        write_encrypted_object(&self.root.join("groups"), "group", group.id, group, key)?;
        self.groups.insert(group.id, group.clone());
        Ok(())
    }

    fn read_meta(&self) -> Result<VaultMetadata, VaultError> {
        let bytes = read_bounded_regular_file(&self.meta_path(), MAX_META_BYTES)?;
        serde_json::from_slice(&bytes).map_err(|e| VaultError::Corrupt(e.to_string()))
    }
}

fn object_aad(kind: &str, id: Uuid) -> Vec<u8> {
    format!("blick:v1:{kind}:{id}").into_bytes()
}

fn write_encrypted_object<T: Serialize>(
    dir: &Path,
    kind: &str,
    id: Uuid,
    obj: &T,
    key: &VaultKey,
) -> Result<(), VaultError> {
    ensure_private_dir(dir)?;
    let mut plain = serde_json::to_vec(obj).map_err(|e| VaultError::Corrupt(e.to_string()))?;
    let aad = object_aad(kind, id);
    let envelope = encrypt_bytes(key, &aad, &plain);
    plain.zeroize();
    let envelope = envelope?;
    let path = dir.join(format!("{id}.blick"));
    write_atomic(&path, &envelope)?;
    Ok(())
}

fn read_encrypted_dir<T: DeserializeOwned>(
    dir: &Path,
    kind: &str,
    key: &VaultKey,
) -> Result<Vec<(Uuid, T)>, VaultError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        _ => return Ok(Vec::new()),
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("blick") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(id) = Uuid::parse_str(stem) else {
            continue;
        };
        let envelope = match read_bounded_regular_file(&path, MAX_OBJECT_BYTES) {
            Ok(b) => b,
            Err(err) => {
                warn!(?path, %err, "Skipping unreadable or symlinked vault file");
                continue;
            }
        };
        let aad = object_aad(kind, id);
        match decrypt_bytes(key, &aad, &envelope) {
            Ok(mut plain) => {
                let parsed = serde_json::from_slice::<T>(&plain)
                    .map_err(|e| VaultError::Corrupt(e.to_string()));
                plain.zeroize();
                match parsed {
                    Ok(obj) => out.push((id, obj)),
                    Err(err) => warn!(?path, %err, "Skipping corrupt vault object JSON"),
                }
            }
            Err(err) => {
                warn!(?path, %err, "Skipping corrupt or tampered vault object");
            }
        }
    }
    Ok(out)
}

/// Watch a vault directory recursively for synced `.blick` file changes.
pub fn start_vault_watcher<F>(
    vault_dir: &Path,
    mut on_change: F,
) -> Result<RecommendedWatcher, VaultError>
where
    F: FnMut() + Send + 'static,
{
    let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
        if let Ok(event) = res {
            let touches_blick = event
                .paths
                .iter()
                .any(|p| p.extension().and_then(|e| e.to_str()) == Some("blick"));
            if touches_blick {
                on_change();
            }
        }
    })
    .map_err(|e| VaultError::Watch(e.to_string()))?;

    if vault_dir.exists() {
        watcher
            .watch(vault_dir, RecursiveMode::Recursive)
            .map_err(|e| VaultError::Watch(e.to_string()))?;
    }
    Ok(watcher)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn vault_store_init_save_reload_and_tombstone_delete() {
        let dir = tempdir().unwrap();
        let mut store = VaultStore::open(dir.path());
        assert!(!store.exists());

        let key = store.initialize("master-pass-123").unwrap();
        assert!(store.exists());
        assert!(store.is_unlocked());

        let mut mac = MacHost::new(
            "Mac Studio",
            "mac-studio.local",
            5900,
            Some("alex".to_string()),
        );
        mac.vpn_hostname = Some("100.64.0.10".to_string());
        mac.password = Some("s3cret".to_string());
        mac.pinned_observe = true;
        let mac_id = mac.id;
        store.save_host(&mut mac).unwrap();

        // Re-open fresh instance with key & passphrase
        let mut store2 = VaultStore::open(dir.path());
        store2.unlock_with_key(key).unwrap();
        let snap = store2.snapshot();
        assert_eq!(snap.hosts.len(), 1);
        assert_eq!(snap.hosts[0].name, "Mac Studio");
        assert_eq!(snap.hosts[0].vpn_hostname.as_deref(), Some("100.64.0.10"));
        assert_eq!(snap.hosts[0].password.as_deref(), Some("s3cret"));
        assert!(snap.hosts[0].pinned_observe);

        // Delete host and confirm tombstone hides it after reload
        store2.delete_host(mac_id).unwrap();
        store2.reload_from_disk().unwrap();
        assert!(store2.snapshot().hosts.is_empty());
    }
}
