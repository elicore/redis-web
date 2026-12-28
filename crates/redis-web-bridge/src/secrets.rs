//! Master-key secret encryption for server credentials at rest.

use crate::layout::{atomic_write, read_optional, ConfigDir};
use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rand::RngCore;
use std::path::Path;

const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

/// Encrypts and decrypts secret fields using the config dir's `master.key`.
pub struct SecretStore {
    key: [u8; KEY_LEN],
}

impl SecretStore {
    /// Loads `master.key`, creating it (0600, 32 random bytes) on first run.
    /// A corrupt or short key is an error, never silently regenerated.
    pub fn open(dir: &ConfigDir) -> Result<Self, String> {
        dir.ensure()?;
        let path = dir.master_key_path();
        let key_bytes = match read_optional(&path)? {
            Some(existing) => existing,
            None => {
                let mut key = [0u8; KEY_LEN];
                OsRng.fill_bytes(&mut key);
                atomic_write(&path, &key, Some(0o600))?;
                key.to_vec()
            }
        };
        Self::from_key_bytes(&path, &key_bytes)
    }

    fn from_key_bytes(path: &Path, bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() != KEY_LEN {
            return Err(format!(
                "{} is corrupt: expected {KEY_LEN} bytes, found {}",
                path.display(),
                bytes.len()
            ));
        }
        let mut key = [0u8; KEY_LEN];
        key.copy_from_slice(bytes);
        Ok(Self { key })
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new_from_slice(&self.key).expect("32-byte key")
    }

    /// Encrypts a plaintext secret into base64(nonce || ciphertext).
    pub fn encrypt(&self, plaintext: &str) -> Result<String, String> {
        let mut nonce = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce);
        let ciphertext = self
            .cipher()
            .encrypt(Nonce::from_slice(&nonce), plaintext.as_bytes())
            .map_err(|_| "secret encryption failed".to_string())?;
        let mut payload = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        payload.extend_from_slice(&nonce);
        payload.extend_from_slice(&ciphertext);
        Ok(B64.encode(payload))
    }

    /// Decrypts a value produced by [`SecretStore::encrypt`].
    pub fn decrypt(&self, encoded: &str) -> Result<String, String> {
        let payload = B64
            .decode(encoded.as_bytes())
            .map_err(|_| "stored secret is not valid base64".to_string())?;
        if payload.len() < NONCE_LEN + 16 {
            return Err("stored secret is truncated".to_string());
        }
        let (nonce, ciphertext) = payload.split_at(NONCE_LEN);
        let plaintext = self
            .cipher()
            .decrypt(Nonce::from_slice(nonce), ciphertext)
            .map_err(|_| "stored secret cannot be decrypted with this master.key".to_string())?;
        String::from_utf8(plaintext).map_err(|_| "decrypted secret is not UTF-8".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let store = SecretStore::open(&layout).unwrap();
        let encrypted = store.encrypt("hunter2").unwrap();
        assert_ne!(encrypted, "hunter2");
        assert_eq!(store.decrypt(&encrypted).unwrap(), "hunter2");
        let encrypted_again = store.encrypt("hunter2").unwrap();
        assert_ne!(
            encrypted, encrypted_again,
            "nonce must differ per encryption"
        );
    }

    #[test]
    fn key_persists_across_reopen_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let store = SecretStore::open(&layout).unwrap();
        let encrypted = store.encrypt("secret").unwrap();
        let reopened = SecretStore::open(&layout).unwrap();
        assert_eq!(reopened.decrypt(&encrypted).unwrap(), "secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(layout.master_key_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn corrupt_key_fails_without_regenerating() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        layout.ensure().unwrap();
        std::fs::write(layout.master_key_path(), b"short").unwrap();
        let error = SecretStore::open(&layout)
            .err()
            .expect("corrupt key must fail");
        assert!(error.contains("corrupt"));
        assert_eq!(std::fs::read(layout.master_key_path()).unwrap(), b"short");
    }

    #[test]
    fn wrong_key_cannot_decrypt() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let a = SecretStore::open(&ConfigDir::at(first.path())).unwrap();
        let b = SecretStore::open(&ConfigDir::at(second.path())).unwrap();
        let encrypted = a.encrypt("x").unwrap();
        assert!(b.decrypt(&encrypted).is_err());
    }
}
