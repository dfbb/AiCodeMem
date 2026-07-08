//! 全局 digest：收集 procedural tier 页 + pitfalls/ 下页的标题+正文，LLM 提炼为跨项目经验清单。
use crate::llm::{ChatMessage, ChatRequest, LlmClient};
use crate::paths::Paths;
use crate::redact::redact;
use anyhow::Result;

/// 收集 wiki 里 procedural tier 页 + pitfalls/ 下页的标题+正文，返回 (素材, 素材哈希)。
pub fn collect_global_material(paths: &Paths) -> Result<(String, String)> {
    let mut parts: Vec<String> = Vec::new();
    for rel in crate::web::routes::wiki_tree(paths)? {
        if matches!(rel.as_str(), "index.md" | "log.md" | "schema.md") {
            continue;
        }
        let full = paths.wiki_dir().join(&rel);
        let Ok(body) = std::fs::read_to_string(&full) else {
            continue;
        };
        let is_procedural = crate::wiki::parse_tier(&body).as_deref() == Some("procedural");
        let is_pitfall = rel.starts_with("pitfalls/");
        if is_procedural || is_pitfall {
            parts.push(format!("## {rel}\n{body}"));
        }
    }
    parts.sort(); // 稳定顺序 → 稳定哈希
    let material = parts.join("\n\n");
    let hash = super::content_hash(&material);
    Ok((material, hash))
}

/// 调 LLM 把素材浓缩为跨项目 digest（redact 后发送）。
pub fn distill_global_digest(llm: &dyn LlmClient, material: &str) -> Result<String> {
    let prompt = format!(
        "You compile a cross-project engineering digest from a personal wiki's durable pages \
         (procedural memory + pitfalls). Produce a concise markdown bullet list of the \
         cross-project lessons and failure modes an engineer should keep in mind across ALL \
         projects. Omit project-specific detail. Output ONLY the bullet list.\n\n# Source pages\n{}",
        redact(material)
    );
    let resp = llm.chat(&ChatRequest {
        messages: vec![ChatMessage {
            role: "user".into(),
            content: prompt,
        }],
        model: String::new(),
    })?;
    Ok(resp.content.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn page(paths: &Paths, rel: &str, tier: &str, body: &str) {
        let full = paths.wiki_dir().join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, format!("---\ntier: {tier}\n---\n{body}")).unwrap();
    }

    #[test]
    fn collect_gathers_procedural_and_pitfalls_only() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        page(&paths, "pitfalls/a.md", "procedural", "avoid X");
        page(&paths, "concepts/b.md", "episodic", "trivial note");
        let (material, h1) = collect_global_material(&paths).unwrap();
        assert!(material.contains("avoid X"), "pitfalls page included");
        assert!(!material.contains("trivial note"), "episodic concept excluded");
        // 稳定哈希：内容不变则哈希不变
        let (_m2, h2) = collect_global_material(&paths).unwrap();
        assert_eq!(h1, h2);
    }

    #[test]
    fn distill_redacts_before_send() {
        struct Cap(std::sync::Mutex<String>);
        impl LlmClient for Cap {
            fn chat(&self, r: &ChatRequest) -> anyhow::Result<crate::llm::ChatResponse> {
                *self.0.lock().unwrap() = r.messages[0].content.clone();
                Ok(crate::llm::ChatResponse {
                    content: "- lesson".into(),
                    ..Default::default()
                })
            }
        }
        let cap = Cap(std::sync::Mutex::new(String::new()));
        let out = distill_global_digest(&cap, "key sk-abcDEF012345678901234567890123").unwrap();
        assert_eq!(out, "- lesson");
        assert!(
            !cap.0
                .lock()
                .unwrap()
                .contains("sk-abcDEF012345678901234567890123"),
            "redacted before send"
        );
    }
}
