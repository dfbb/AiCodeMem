//! 检索式项目投影管线的组件：读文档(剥离自身受控区块)、提炼方向/关键词、浓缩记忆。
use crate::llm::{ChatMessage, ChatRequest, LlmClient};
use crate::projector::block::strip_managed_block;
use crate::redact::redact;
use anyhow::Result;
use std::path::Path;

/// 聚合 README + AGENTS.md/CLAUDE.md（剥离 aicodemem 受控区块）+ docs/ 下 markdown。
/// None = 剥离后正文不足 min_chars。Some((docs, docs_hash))。
pub fn read_project_docs(root: &Path, min_chars: usize) -> Result<Option<(String, String)>> {
    let mut parts: Vec<String> = Vec::new();
    // README(.md)
    for name in ["README.md", "README"] {
        if let Ok(s) = std::fs::read_to_string(root.join(name)) {
            parts.push(s);
            break;
        }
    }
    // AGENTS.md / CLAUDE.md —— 先剥离 aicodemem 受控区块（防自反馈）
    for name in ["AGENTS.md", "CLAUDE.md"] {
        if let Ok(s) = std::fs::read_to_string(root.join(name)) {
            let stripped = strip_managed_block(&s);
            if !stripped.trim().is_empty() {
                parts.push(stripped);
            }
        }
    }
    // docs/ 下的 markdown（一层，稳定顺序）
    let docs_dir = root.join("docs");
    if docs_dir.is_dir() {
        let mut names: Vec<_> = std::fs::read_dir(&docs_dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("md"))
            .collect();
        names.sort();
        for p in names {
            if let Ok(s) = std::fs::read_to_string(&p) {
                parts.push(s);
            }
        }
    }
    let docs = parts.join("\n\n");
    if docs.trim().chars().count() < min_chars {
        return Ok(None);
    }
    let hash = crate::projector::content_hash(&docs);
    Ok(Some((docs, hash)))
}

/// LLM 从项目文档得出 (方向摘要, 关键词列表)。redact 后发送。
pub fn extract_direction_keywords(
    llm: &dyn LlmClient,
    docs: &str,
) -> Result<(String, Vec<String>)> {
    let prompt = format!(
        "Read these project docs and output TWO lines:\n\
         Line 1: DIRECTION: <one-sentence summary of what this project is about>\n\
         Line 2: KEYWORDS: <comma-separated technical keywords>\n\n# Docs\n{}",
        redact(docs)
    );
    let resp = llm.chat(&ChatRequest {
        messages: vec![ChatMessage {
            role: "user".into(),
            content: prompt,
        }],
        model: String::new(),
    })?;
    let mut direction = String::new();
    let mut keywords = Vec::new();
    for line in resp.content.lines() {
        if let Some(d) = line.trim().strip_prefix("DIRECTION:") {
            direction = d.trim().to_string();
        }
        if let Some(k) = line.trim().strip_prefix("KEYWORDS:") {
            keywords = k
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    Ok((direction, keywords))
}

/// LLM 把命中经验页全文浓缩为项目针对性记忆正文。redact 后发送。
pub fn distill_project_memory(
    llm: &dyn LlmClient,
    hits: &[(String, String)],
    direction: &str,
) -> Result<String> {
    let mut src = String::new();
    for (path, body) in hits {
        src.push_str(&format!("## {path}\n{}\n\n", redact(body)));
    }
    let prompt = format!(
        "Project direction: {}\n\nFrom the following past-experience pages, distill a concise \
         markdown bullet list of lessons and failure modes relevant to THIS project. \
         Output ONLY the bullet list.\n\n# Experience pages\n{}",
        redact(direction),
        src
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
    use crate::projector::block::write_managed_block;
    use tempfile::tempdir;

    #[test]
    fn read_docs_strips_managed_block_and_enforces_min() {
        let tmp = tempdir().unwrap();
        // README 足够长
        std::fs::write(tmp.path().join("README.md"), "x".repeat(300)).unwrap();
        // AGENTS.md 含 aicodemem 受控区块 —— 必须被剥离，不计入
        let agents =
            write_managed_block(Some("# real agents\n"), "AUTO GENERATED MEMORY").unwrap();
        std::fs::write(tmp.path().join("AGENTS.md"), agents).unwrap();
        let (docs, h1) = read_project_docs(tmp.path(), 200).unwrap().unwrap();
        assert!(!docs.contains("AUTO GENERATED MEMORY"), "self-projected block stripped");
        assert!(docs.contains("real agents"));
        // 稳定哈希
        let (_d, h2) = read_project_docs(tmp.path(), 200).unwrap().unwrap();
        assert_eq!(h1, h2);
        // 文档不足 → None
        let bare = tempdir().unwrap();
        std::fs::write(bare.path().join("README.md"), "short").unwrap();
        assert!(read_project_docs(bare.path(), 200).unwrap().is_none());
    }

    #[test]
    fn distill_reads_full_body_not_snippet_and_redacts() {
        struct Cap(std::sync::Mutex<String>);
        impl LlmClient for Cap {
            fn chat(&self, r: &ChatRequest) -> anyhow::Result<crate::llm::ChatResponse> {
                *self.0.lock().unwrap() = r.messages[0].content.clone();
                Ok(crate::llm::ChatResponse {
                    content: "- project memory".into(),
                    ..Default::default()
                })
            }
        }
        let cap = Cap(std::sync::Mutex::new(String::new()));
        let hits = vec![(
            "pitfalls/a.md".to_string(),
            "FULL BODY with token sk-abcDEF012345678901234567890123".to_string(),
        )];
        let out = distill_project_memory(&cap, &hits, "web backend").unwrap();
        assert_eq!(out, "- project memory");
        let sent = cap.0.lock().unwrap().clone();
        assert!(sent.contains("FULL BODY"), "full page body used, not snippet");
        assert!(
            !sent.contains("sk-abcDEF012345678901234567890123"),
            "redacted"
        );
    }
}
