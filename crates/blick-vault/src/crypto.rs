//! Authenticated encryption (`XChaCha20-Poly1305`) and password key derivation (`Argon2id`).

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::VaultError;

const ENVELOPE_MAGIC: &[u8; 8] = b"BLICK1\x00\x00";
const NONCE_LEN: usize = 24;
const CANARY_PLAINTEXT: &[u8] = b"blick-vault-v1-verified";
const CANARY_AAD: &[u8] = b"blick:v1:canary";
const MIN_ARGON2_M_COST_KIB: u32 = 4_096;
const MAX_ARGON2_M_COST_KIB: u32 = 524_288; // 512 MiB upper bound against KDF OOM DoS
const MAX_ARGON2_T_COST: u32 = 20;
const MAX_ARGON2_P_COST: u32 = 8;

/// 256-bit vault master key zeroized automatically on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct VaultKey([u8; 32]);

impl VaultKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Argon2id parameters stored in plaintext `vault.meta.json` alongside the encrypted canary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultMetadata {
    pub version: u32,
    pub salt_b64: String,
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
    pub canary_b64: String,
}

impl VaultMetadata {
    /// Create new metadata with a random 16-byte salt and derive the master key from `passphrase`.
    pub fn initialize(passphrase: &str) -> Result<(Self, VaultKey), VaultError> {
        let m_cost_kib = if cfg!(test) { 4_096 } else { 65_536 };
        let t_cost = if cfg!(test) { 1 } else { 3 };
        let p_cost = 1;

        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|e| VaultError::Crypto(format!("CSPRNG failed: {e}")))?;
        let key = derive_key(passphrase, &salt, m_cost_kib, t_cost, p_cost)?;
        let canary = encrypt_bytes(&key, CANARY_AAD, CANARY_PLAINTEXT)?;

        let meta = Self {
            version: 1,
            salt_b64: B64.encode(salt),
            m_cost_kib,
            t_cost,
            p_cost,
            canary_b64: B64.encode(canary),
        };
        Ok((meta, key))
    }

    /// Derive key from `passphrase` and verify it against the stored AEAD canary.
    pub fn unlock_with_passphrase(&self, passphrase: &str) -> Result<VaultKey, VaultError> {
        self.validate_params()?;
        let salt = B64
            .decode(&self.salt_b64)
            .map_err(|_| VaultError::Corrupt("invalid vault salt encoding".to_string()))?;
        if !(16..=64).contains(&salt.len()) {
            return Err(VaultError::Corrupt(format!(
                "invalid vault salt length ({} bytes)",
                salt.len()
            )));
        }
        let key = derive_key(passphrase, &salt, self.m_cost_kib, self.t_cost, self.p_cost)?;
        self.verify_key(&key)?;
        Ok(key)
    }

    /// Verify a raw 32-byte key (e.g. loaded from OS Keychain) against the stored canary.
    pub fn verify_key(&self, key: &VaultKey) -> Result<(), VaultError> {
        if self.version != 1 {
            return Err(VaultError::Corrupt(format!(
                "unsupported vault metadata version {}",
                self.version
            )));
        }
        let canary = B64
            .decode(&self.canary_b64)
            .map_err(|_| VaultError::Corrupt("invalid vault canary encoding".to_string()))?;
        let mut decrypted = decrypt_bytes(key, CANARY_AAD, &canary)
            .map_err(|_| VaultError::InvalidPassphrase)?;
        let ok = decrypted.as_slice() == CANARY_PLAINTEXT;
        decrypted.zeroize();
        if !ok {
            return Err(VaultError::InvalidPassphrase);
        }
        Ok(())
    }

    fn validate_params(&self) -> Result<(), VaultError> {
        if self.version != 1 {
            return Err(VaultError::Corrupt(format!(
                "unsupported vault metadata version {}",
                self.version
            )));
        }
        if !(MIN_ARGON2_M_COST_KIB..=MAX_ARGON2_M_COST_KIB).contains(&self.m_cost_kib)
            || !(1..=MAX_ARGON2_T_COST).contains(&self.t_cost)
            || !(1..=MAX_ARGON2_P_COST).contains(&self.p_cost)
        {
            return Err(VaultError::Corrupt(format!(
                "Argon2id parameters out of safe bounds (m={}, t={}, p={})",
                self.m_cost_kib, self.t_cost, self.p_cost
            )));
        }
        Ok(())
    }
}

fn derive_key(
    passphrase: &str,
    salt: &[u8],
    m_cost_kib: u32,
    t_cost: u32,
    p_cost: u32,
) -> Result<VaultKey, VaultError> {
    let params = Params::new(m_cost_kib, t_cost, p_cost, Some(32))
        .map_err(|e| VaultError::Crypto(format!("invalid Argon2id params: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; 32];
    argon2
        .hash_password_into(passphrase.as_bytes(), salt, &mut out)
        .map_err(|e| VaultError::Crypto(format!("Argon2id failed: {e}")))?;
    Ok(VaultKey(out))
}

/// Encrypt `plaintext` with `XChaCha20-Poly1305` and authenticated associated data `aad`.
pub fn encrypt_bytes(key: &VaultKey, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, VaultError> {
    let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce_bytes)
        .map_err(|e| VaultError::Crypto(format!("CSPRNG failed: {e}")))?;
    let nonce = XNonce::from_slice(&nonce_bytes);

    let ciphertext = cipher
        .encrypt(nonce, Payload { msg: plaintext, aad })
        .map_err(|_| VaultError::Crypto("AEAD encryption failed".to_string()))?;

    let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(ENVELOPE_MAGIC);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypt an envelope produced by [`encrypt_bytes`], rejecting tampering or mismatched `aad`.
pub fn decrypt_bytes(key: &VaultKey, aad: &[u8], envelope: &[u8]) -> Result<Vec<u8>, VaultError> {
    let header_len = ENVELOPE_MAGIC.len() + NONCE_LEN;
    if envelope.len() < header_len + 16 || &envelope[..ENVELOPE_MAGIC.len()] != ENVELOPE_MAGIC {
        return Err(VaultError::Corrupt("invalid .blick envelope header".to_string()));
    }
    let nonce = XNonce::from_slice(&envelope[ENVELOPE_MAGIC.len()..header_len]);
    let ciphertext = &envelope[header_len..];
    let cipher = XChaCha20Poly1305::new(key.as_bytes().into());

    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| VaultError::Crypto("AEAD authentication failed".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_and_aead_roundtrip_and_tamper_rejection() {
        let (meta, key) = VaultMetadata::initialize("correct-horse-battery").unwrap();
        assert!(meta.unlock_with_passphrase("correct-horse-battery").is_ok());
        assert!(matches!(
            meta.unlock_with_passphrase("wrong-pass"),
            Err(VaultError::InvalidPassphrase)
        ));

        let mut env = encrypt_bytes(&key, b"blick:v1:host:123", b"secret-host-json").unwrap();
        let plain = decrypt_bytes(&key, b"blick:v1:host:123", &env).unwrap();
        assert_eq!(plain, b"secret-host-json");

        // Wrong AAD (file moved across object IDs) must fail.
        assert!(decrypt_bytes(&key, b"blick:v1:host:999", &env).is_err());

        // Bit-flip in ciphertext must fail.
        let last = env.len() - 1;
        env[last] ^= 0x01;
        assert!(decrypt_bytes(&key, b"blick:v1:host:123", &env).is_err());

        // Extreme Argon2id parameters or unsupported version must be rejected before KDF runs.
        let mut dos_meta = meta.clone();
        dos_meta.m_cost_kib = 4_000_000;
        assert!(matches!(
            dos_meta.unlock_with_passphrase("correct-horse-battery"),
            Err(VaultError::Corrupt(_))
        ));
        let mut bad_ver = meta;
        bad_ver.version = 99;
        assert!(matches!(bad_ver.verify_key(&key), Err(VaultError::Corrupt(_))));
    }
}
