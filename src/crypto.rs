//! Master key management and AES-256-GCM credential encryption.
//!
//! Storage layout per ciphertext: base64(nonce(12B) || ciphertext || tag(16B)).
//! A fresh random 96-bit nonce is drawn for every encryption; nonces are never
//! reused under a given master key. The field name is passed as AAD so a
//! ciphertext cannot be relocated to a different settings field.
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::path::Path;

#[derive(Clone)]
pub struct MasterKey([u8; 32]);

impl MasterKey {
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            ensure_private_file(path)?;
            let bytes = std::fs::read(path).with_context(|| "read master.key")?;
            let arr: [u8; 32] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| anyhow!("master.key must be exactly 32 bytes"))?;
            return Ok(Self(arr));
        }
        let mut key = [0u8; 32];
        getrandom::getrandom(&mut key).map_err(|e| anyhow!("getrandom: {e}"))?;
        write_0600(path, &key)?;
        Ok(Self(key))
    }

    pub fn encrypt(&self, plaintext: &[u8], aad: &[u8]) -> String {
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&self.0));
        let mut nonce_bytes = [0u8; 12];
        getrandom::getrandom(&mut nonce_bytes).expect("getrandom nonce");
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ct = cipher
            .encrypt(nonce, Payload { msg: plaintext, aad })
            .expect("aes-gcm encrypt is infallible for valid key");
        let mut out = Vec::with_capacity(12 + ct.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct); // ct already includes the 16-byte tag
        STANDARD.encode(out)
    }

    pub fn decrypt(&self, b64: &str, aad: &[u8]) -> Result<Vec<u8>> {
        let raw = STANDARD.decode(b64).context("base64 decode ciphertext")?;
        if raw.len() < 12 + 16 {
            return Err(anyhow!("ciphertext too short"));
        }
        let (nonce_bytes, ct) = raw.split_at(12);
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&self.0));
        cipher
            .decrypt(Nonce::from_slice(nonce_bytes), Payload { msg: ct, aad })
            .map_err(|_| anyhow!("GCM tag verification failed (corrupt or tampered)"))
    }
}

pub fn encrypt_api_key(mk: &MasterKey, key: &str, field: &str) -> String {
    mk.encrypt(key.as_bytes(), field.as_bytes())
}

pub fn decrypt_api_key(mk: &MasterKey, enc: &str, field: &str) -> Result<String> {
    let bytes = mk.decrypt(enc, field.as_bytes())?;
    String::from_utf8(bytes).context("decrypted api key is not valid UTF-8")
}

/// Refuse to load a secret file that is group/world accessible — a copied or
/// restored key with loose permissions silently defeats the 0600 create path.
#[cfg(unix)]
pub fn ensure_private_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(anyhow!(
            "{} is group/world accessible (mode {:03o}); fix with: chmod 600 {}",
            path.display(),
            mode & 0o777,
            path.display()
        ));
    }
    Ok(())
}
#[cfg(not(unix))]
pub fn ensure_private_file(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn write_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    f.write_all(bytes)?;
    Ok(())
}
#[cfg(not(unix))]
fn write_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn roundtrip_encrypt_decrypt() {
        let tmp = tempdir().unwrap();
        let mk = MasterKey::load_or_create(&tmp.path().join("master.key")).unwrap();
        let enc = mk.encrypt(b"sk-secret-123", b"llm.api_key");
        let dec = mk.decrypt(&enc, b"llm.api_key").unwrap();
        assert_eq!(dec, b"sk-secret-123");
    }

    #[test]
    fn nonce_differs_per_encryption() {
        let tmp = tempdir().unwrap();
        let mk = MasterKey::load_or_create(&tmp.path().join("master.key")).unwrap();
        let a = mk.encrypt(b"same", b"f");
        let b = mk.encrypt(b"same", b"f");
        assert_ne!(a, b, "each encryption must use a fresh random nonce");
    }

    #[test]
    fn wrong_aad_fails() {
        let tmp = tempdir().unwrap();
        let mk = MasterKey::load_or_create(&tmp.path().join("master.key")).unwrap();
        let enc = mk.encrypt(b"secret", b"llm.api_key");
        assert!(mk.decrypt(&enc, b"other.field").is_err());
    }

    #[test]
    fn tampered_ciphertext_rejected() {
        let tmp = tempdir().unwrap();
        let mk = MasterKey::load_or_create(&tmp.path().join("master.key")).unwrap();
        let mut enc = mk.encrypt(b"secret", b"f");
        enc.pop();
        enc.push('A');
        assert!(mk.decrypt(&enc, b"f").is_err());
    }

    #[test]
    fn key_file_is_0600() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("master.key");
        MasterKey::load_or_create(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);

            // A key file that became group/world readable must be refused.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(MasterKey::load_or_create(&path).is_err(), "loose perms rejected");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(MasterKey::load_or_create(&path).is_ok());
        }
    }
}
