//! OS Keychain (macOS) and Credential Manager (Windows) integration for seamless vault unlock.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use keyring::Entry;
use zeroize::Zeroize;

use crate::VaultError;
use crate::crypto::VaultKey;

const SERVICE_NAME: &str = "io.github.alexvikman.blick";
const ACCOUNT_NAME: &str = "vault-master-key";

/// Persist the 32-byte vault key in the OS keychain/credential manager.
pub fn store_vault_key(key: &VaultKey) -> Result<(), VaultError> {
    let entry = Entry::new(SERVICE_NAME, ACCOUNT_NAME)
        .map_err(|e| VaultError::Keychain(e.to_string()))?;
    let mut encoded = B64.encode(key.as_bytes());
    let res = entry
        .set_password(&encoded)
        .map_err(|e| VaultError::Keychain(e.to_string()));
    encoded.zeroize();
    res
}

/// Load the stored 32-byte vault key from the OS keychain, if present.
pub fn load_vault_key() -> Result<Option<VaultKey>, VaultError> {
    let entry = Entry::new(SERVICE_NAME, ACCOUNT_NAME)
        .map_err(|e| VaultError::Keychain(e.to_string()))?;
    match entry.get_password() {
        Ok(mut encoded) => {
            let decoded = B64.decode(&encoded);
            encoded.zeroize();
            let mut bytes = decoded
                .map_err(|_| VaultError::Keychain("corrupt keychain vault key".to_string()))?;
            if bytes.len() != 32 {
                bytes.zeroize();
                return Err(VaultError::Keychain(
                    "unexpected vault key length in keychain".to_string(),
                ));
            }
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes);
            bytes.zeroize();
            Ok(Some(VaultKey::from_bytes(arr)))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(VaultError::Keychain(err.to_string())),
    }
}

/// Remove the vault key from the OS keychain.
pub fn delete_vault_key() -> Result<(), VaultError> {
    let entry = Entry::new(SERVICE_NAME, ACCOUNT_NAME)
        .map_err(|e| VaultError::Keychain(e.to_string()))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(VaultError::Keychain(err.to_string())),
    }
}
