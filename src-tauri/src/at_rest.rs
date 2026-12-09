//! Encryption and retention for the small local files the app keeps at rest
//! (crash reports, feedback notes).
//!
//! Each kind of file gets its own key, derived from the base key and a label,
//! so one kind can never be decrypted with another's key.

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

const NONCE_LEN: usize = 12;

/// Key for one kind of file: SHA-256 of the base key followed by `label`.
fn derive_key(label: &[u8]) -> Option<Vec<u8>> {
    let base_key = crate::db::crypto::get_or_create_base_key().ok()?;
    let mut hasher = Sha256::new();
    hasher.update(base_key.as_bytes());
    hasher.update(label);
    Some(hasher.finalize().to_vec())
}

/// Encrypts `plaintext` as nonce || ciphertext.
///
/// Falls back to plaintext when no key is available, so the file is still
/// written; `what` names the file kind in the warning.
pub(crate) fn encrypt(label: &[u8], plaintext: &str, what: &str) -> Vec<u8> {
    if let Some(key_bytes) = derive_key(label) {
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key_bytes));
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        if let Ok(ciphertext) = cipher.encrypt(&nonce, plaintext.as_bytes()) {
            let mut blob = Vec::with_capacity(NONCE_LEN + ciphertext.len());
            blob.extend_from_slice(&nonce);
            blob.extend_from_slice(&ciphertext);
            return blob;
        }
    }
    tracing::warn!("Could not encrypt {what} — writing plaintext as a fallback");
    plaintext.as_bytes().to_vec()
}

/// Decrypts a blob written by [`encrypt`] with the same `label`.
pub(crate) fn decrypt(label: &[u8], blob: &[u8]) -> Option<String> {
    if blob.len() <= NONCE_LEN {
        return None;
    }
    let key_bytes = derive_key(label)?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key_bytes));
    let nonce = Nonce::from_slice(&blob[..NONCE_LEN]);
    let plaintext = cipher.decrypt(nonce, &blob[NONCE_LEN..]).ok()?;
    String::from_utf8(plaintext).ok()
}

/// Deletes files in `dir` last modified more than `retention_days` ago.
pub(crate) fn prune_older_than(dir: &Path, retention_days: u64) {
    let max_age = Duration::from_secs(retention_days * 24 * 60 * 60);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let age = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|modified| modified.elapsed().ok());
        if age.map(|a| a > max_age).unwrap_or(false) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
