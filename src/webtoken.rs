//! Web login token: 32 random bytes hex-encoded, stored 0600, printed once.
use anyhow::{anyhow, Context, Result};
use std::path::Path;

pub fn load_or_create(path: &Path) -> Result<String> {
    if path.exists() {
        crate::crypto::ensure_private_file(path)?;
        return Ok(std::fs::read_to_string(path).context("read web.token")?.trim().to_string());
    }
    generate_and_write(path)
}

pub fn reset(path: &Path) -> Result<String> {
    if path.exists() {
        std::fs::remove_file(path).context("remove old web.token")?;
    }
    generate_and_write(path)
}

fn generate_and_write(path: &Path) -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow!("getrandom: {e}"))?;
    let token = hex(&bytes);
    write_0600(path, token.as_bytes())?;
    Ok(token)
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(unix)]
fn write_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true).create(true).truncate(true).mode(0o600)
        .open(path).with_context(|| format!("create {}", path.display()))?;
    f.write_all(bytes)?;
    Ok(())
}
#[cfg(not(unix))]
fn write_0600(path: &Path, bytes: &[u8]) -> Result<()> { std::fs::write(path, bytes)?; Ok(()) }

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn create_is_stable_reset_changes() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("web.token");
        let a = load_or_create(&path).unwrap();
        let b = load_or_create(&path).unwrap();
        assert_eq!(a, b, "load must be stable across calls");
        let c = reset(&path).unwrap();
        assert_ne!(a, c, "reset must produce a new token");
        assert_eq!(a.len(), 64, "32 bytes hex-encoded");
    }
}
