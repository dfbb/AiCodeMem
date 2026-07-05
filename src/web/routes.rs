//! REST handler logic. Pure helpers are unit-tested; axum wiring lives in server.rs.
use crate::paths::Paths;
use crate::projector::safety::resolve_write_path;
use crate::config::Settings;
use anyhow::Result;

/// Mask a key: returns "****" + last 4 chars, or all-stars if shorter than 4.
pub fn mask_key(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 4 {
        return "*".repeat(chars.len());
    }
    let last4: String = chars[chars.len() - 4..].iter().collect();
    format!("****{last4}")
}

/// Stable GET shape. Only display fields; never the ciphertext or plaintext key.
pub fn settings_view(s: &Settings) -> serde_json::Value {
    serde_json::json!({
        "llm": {
            "provider": s.llm.provider,
            "base_url": s.llm.base_url,
            "model": s.llm.model,
            "api_key_masked": s.llm.api_key_masked,
        }
    })
}

/// Inner `llm` object of `PUT /api/settings`. Absent/empty api_key => keep key.
#[derive(serde::Deserialize)]
pub struct LlmUpdate {
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
}

/// Apply update in place. Non-key fields overwrite when present; a non-empty
/// api_key is encrypted (field="llm.api_key") and its mask recomputed. Does not
/// persist — caller saves and updates shared state.
pub fn apply_llm_update(s: &mut Settings, up: &LlmUpdate, mk: &crate::crypto::MasterKey) {
    if let Some(p) = &up.provider { s.llm.provider = p.clone(); }
    if let Some(b) = &up.base_url { s.llm.base_url = b.clone(); }
    if let Some(m) = &up.model { s.llm.model = m.clone(); }
    if let Some(k) = &up.api_key {
        if !k.is_empty() {
            s.llm.api_key_enc = crate::crypto::encrypt_api_key(mk, k, "llm.api_key");
            s.llm.api_key_masked = mask_key(k);
        }
    }
}

fn confine(paths: &Paths, rel: &str) -> Result<std::path::PathBuf> {
    resolve_write_path(&paths.wiki_dir(), rel)
}

pub fn read_wiki_page(paths: &Paths, rel: &str) -> Result<String> {
    let p = confine(paths, rel)?;
    Ok(std::fs::read_to_string(p)?)
}

pub fn save_wiki_page(paths: &Paths, rel: &str, body: &str) -> Result<()> {
    if std::path::Path::new(rel).extension().and_then(|e| e.to_str()) != Some("md") {
        anyhow::bail!("wiki page must end in .md: {rel}");
    }
    // Archived pages are frozen history — same rule as the LLM ops path.
    if rel == ".archive" || rel.starts_with(".archive/") {
        anyhow::bail!("cannot write into .archive/: {rel}");
    }
    let p = confine(paths, rel)?;
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::wiki::atomic_write(&p, body)?;
    Ok(())
}

pub fn wiki_tree(paths: &Paths) -> Result<Vec<String>> {
    let wiki = paths.wiki_dir();
    let archive = paths.wiki_archive_dir();
    let mut out = Vec::new();
    let mut stack = vec![wiki.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.starts_with(&archive) {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                out.push(
                    path.strip_prefix(&wiki)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use tempfile::tempdir;

    #[test]
    fn mask_shows_last_four() {
        assert_eq!(mask_key("sk-abcd1234"), "****1234");
        assert_eq!(mask_key(""), "");
    }

    #[test]
    fn settings_view_has_stable_nested_shape_without_secrets() {
        let mut s = crate::config::Settings::default();
        s.llm.provider = "openai".into();
        s.llm.base_url = "https://api.openai.com/v1".into();
        s.llm.model = "gpt-x".into();
        s.llm.api_key_enc = "SECRET_ENC".into();
        s.llm.api_key_masked = "****1234".into();
        let v = settings_view(&s);
        assert_eq!(v["llm"]["provider"], "openai");
        assert_eq!(v["llm"]["base_url"], "https://api.openai.com/v1");
        assert_eq!(v["llm"]["model"], "gpt-x");
        assert_eq!(v["llm"]["api_key_masked"], "****1234");
        // 绝不泄露密文或明文字段
        let dump = v.to_string();
        assert!(!dump.contains("SECRET_ENC"), "api_key_enc never serialized");
        assert!(v["llm"].get("api_key").is_none(), "no plaintext key field");
        assert!(v["llm"].get("api_key_enc").is_none(), "no enc field");
    }

    #[test]
    fn apply_update_encrypts_new_key_and_preserves_on_empty() {
        use crate::crypto::MasterKey;
        let tmp = tempfile::tempdir().unwrap();
        let mk = MasterKey::load_or_create(&tmp.path().join("master.key")).unwrap();
        let mut s = crate::config::Settings::default();
        s.llm.api_key_enc = "OLD_ENC".into();
        s.llm.api_key_masked = "****old0".into();

        // 非 key 字段更新 + 新 key
        let up = LlmUpdate {
            provider: Some("anthropic".into()),
            base_url: Some("https://api.anthropic.com".into()),
            model: Some("claude-x".into()),
            api_key: Some("sk-newSECRET99".into()),
        };
        apply_llm_update(&mut s, &up, &mk);
        assert_eq!(s.llm.provider, "anthropic");
        assert_eq!(s.llm.base_url, "https://api.anthropic.com");
        assert_eq!(s.llm.model, "claude-x");
        assert_ne!(s.llm.api_key_enc, "OLD_ENC", "new key re-encrypted");
        assert_ne!(s.llm.api_key_enc, "sk-newSECRET99", "stored ciphertext, not plaintext");
        assert_eq!(s.llm.api_key_masked, "****ET99", "masked = ****+last4");
        // 密文可解回明文
        let dec = crate::crypto::decrypt_api_key(&mk, &s.llm.api_key_enc, "llm.api_key").unwrap();
        assert_eq!(dec, "sk-newSECRET99");

        // 空 key => 保留旧密文与旧 masked
        let prev_enc = s.llm.api_key_enc.clone();
        let up2 = LlmUpdate { provider: None, base_url: None, model: None, api_key: Some("".into()) };
        apply_llm_update(&mut s, &up2, &mk);
        assert_eq!(s.llm.api_key_enc, prev_enc, "empty key leaves ciphertext untouched");
        assert_eq!(s.llm.api_key_masked, "****ET99");
    }

    #[test]
    fn wiki_page_read_write_is_path_confined() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        save_wiki_page(&paths, "concepts/a.md", "hello").unwrap();
        assert_eq!(read_wiki_page(&paths, "concepts/a.md").unwrap(), "hello");
        assert!(save_wiki_page(&paths, "../escape.md", "x").is_err());
        assert!(read_wiki_page(&paths, "../../etc/passwd").is_err());
    }

    #[test]
    fn wiki_tree_lists_pages() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        save_wiki_page(&paths, "index.md", "i").unwrap();
        save_wiki_page(&paths, "concepts/a.md", "a").unwrap();
        let tree = wiki_tree(&paths).unwrap();
        assert!(tree.contains(&"index.md".to_string()));
        assert!(tree.contains(&"concepts/a.md".to_string()));
    }
}
