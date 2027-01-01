use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Key, Nonce,
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rand::RngCore;
use serde::{de::DeserializeOwned, Serialize};
use std::fs;
use std::path::Path;

const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

#[derive(Clone)]
pub struct CryptoService {
    key: [u8; KEY_LEN],
}

impl Drop for CryptoService {
    fn drop(&mut self) {
        self.zeroize_key();
    }
}

impl CryptoService {
    fn zeroize_key(&mut self) {
        self.key.fill(0);
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }

    pub fn load_or_create(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)
            .with_context(|| format!("failed to create data dir {}", data_dir.display()))?;
        let key_path = data_dir.join("master.key");

        if key_path.exists() {
            let bytes = fs::read(&key_path)
                .with_context(|| format!("failed to read master key {}", key_path.display()))?;
            if bytes.len() != KEY_LEN {
                bail!(
                    "invalid master key length at {} (expected {KEY_LEN} bytes, got {})",
                    key_path.display(),
                    bytes.len()
                );
            }
            let mut key = [0u8; KEY_LEN];
            key.copy_from_slice(&bytes);
            enforce_0600(&key_path)?;
            return Ok(Self { key });
        }

        let mut key = [0u8; KEY_LEN];
        rand::thread_rng().fill_bytes(&mut key);

        let tmp_path = data_dir.join(format!("master.key.tmp.{}", std::process::id()));
        write_private_file(&tmp_path, &key)?;
        fs::rename(&tmp_path, &key_path)
            .with_context(|| format!("failed to persist master key {}", key_path.display()))?;
        enforce_0600(&key_path)?;

        Ok(Self { key })
    }

    pub fn encrypt(&self, plaintext: &[u8]) -> Result<String> {
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&self.key));
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let ciphertext = cipher
            .encrypt(nonce, plaintext)
            .map_err(|e| anyhow::anyhow!("AES-GCM encryption failed: {e}"))?;

        let mut combined = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&ciphertext);
        Ok(STANDARD.encode(combined))
    }

    pub fn decrypt(&self, encoded: &str) -> Result<Vec<u8>> {
        let combined = STANDARD
            .decode(encoded.trim())
            .context("invalid base64 in encrypted payload")?;
        if combined.len() < NONCE_LEN {
            bail!("encrypted payload too short");
        }
        let (nonce_bytes, ciphertext) = combined.split_at(NONCE_LEN);
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&self.key));
        let nonce = Nonce::from_slice(nonce_bytes);
        cipher
            .decrypt(nonce, ciphertext)
            .map_err(|e| anyhow::anyhow!("AES-GCM decryption failed: {e}"))
    }

    pub fn encrypt_json<T: Serialize>(&self, value: &T) -> Result<String> {
        let json = serde_json::to_vec(value).context("failed to serialize secret payload")?;
        self.encrypt(&json)
    }

    pub fn decrypt_json<T: DeserializeOwned>(&self, encoded: &str) -> Result<T> {
        let bytes = self.decrypt(encoded)?;
        serde_json::from_slice(&bytes).context("failed to deserialize secret payload")
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes).with_context(|| format!("failed to write {}", path.display()))
    }
}

fn enforce_0600(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set 0600 on {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SecretPayload;
    use std::collections::HashMap;
    use tempfile::tempdir;

    #[test]
    fn key_generation_permissions_and_roundtrip() {
        let tmp = tempdir().unwrap();
        let crypto = CryptoService::load_or_create(tmp.path()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(tmp.path().join("master.key")).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }

        let payload = SecretPayload {
            api_key: Some("sk-ant-test-123456".into()),
            base_url: Some("https://api.anthropic.com".into()),
            model: Some("claude-sonnet-4".into()),
            extra_env: HashMap::from([("FOO".into(), "bar".into())]),
            files: HashMap::from([(".claude/.credentials.json".into(), "{\"a\":1}".into())]),
            ..Default::default()
        };

        let enc = crypto.encrypt_json(&payload).unwrap();
        // Ensure reloading uses the same key
        let crypto2 = CryptoService::load_or_create(tmp.path()).unwrap();
        let dec: SecretPayload = crypto2.decrypt_json(&enc).unwrap();
        assert_eq!(dec.api_key.as_deref(), Some("sk-ant-test-123456"));
        assert_eq!(dec.extra_env.get("FOO").map(String::as_str), Some("bar"));
        assert!(crypto2.decrypt("not-valid-base64!").is_err());
    }

    #[test]
    fn crypto_service_zeroizes_key_on_drop() {
        let mut crypto = CryptoService { key: [0xA5; KEY_LEN] };
        assert!(crypto.key.iter().all(|&b| b == 0xA5));
        crypto.zeroize_key();
        assert!(crypto.key.iter().all(|&b| b == 0));

        // Ensure normal Drop runs cleanly for a live instance loaded from disk.
        let tmp = tempdir().unwrap();
        let loaded = CryptoService::load_or_create(tmp.path()).unwrap();
        assert!(loaded.key.iter().any(|&b| b != 0));
        drop(loaded);
    }
}
