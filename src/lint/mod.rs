//! Periodic wiki health check + improvement re-eval.
pub mod reeval;

use crate::db::Db;
use crate::llm::{ChatMessage, ChatRequest, LlmClient, LlmPrivacy, is_local_endpoint};
use crate::paths::Paths;
use crate::redact::redact;
use crate::wiki::journal::{commit_file_ops, op_id_for_lint};
use crate::wiki::FileOp;
use anyhow::Result;

pub fn build_lint_prompt(index_md: &str, sampled_pages: &[(String, String)]) -> String {
    let mut s = String::new();
    s.push_str(
        "You are the wiki linter. Find contradictions, stale claims, orphan pages, and missing \
         cross-links. Return a JSON array of file operations.\n\n# index.md\n",
    );
    s.push_str(&redact(index_md));
    s.push_str("\n\n# sampled pages\n");
    for (path, body) in sampled_pages {
        s.push_str(&format!("## {path}\n{}\n\n", redact(body)));
    }
    s
}

pub fn parse_lint_ops(llm_json: &str) -> Result<Vec<FileOp>> {
    // Reuse plan 05's op parsing shape.
    crate::extractor::ingest::parse_ops(llm_json)
}

/// Run one lint pass. Returns number of ops applied (0 if privacy/absence skips the LLM).
pub fn run_lint(
    db: &mut Db,
    paths: &Paths,
    llm: Option<&dyn LlmClient>,
    privacy: &str,
    llm_base_url: &str,
    index_md: &str,
    sampled: &[(String, String)],
    now_ms: i64,
) -> Result<usize> {
    let privacy = LlmPrivacy::parse(privacy)?;
    let Some(llm) = llm else { return Ok(0); };
    match privacy {
        LlmPrivacy::Disabled => return Ok(0),
        LlmPrivacy::LocalOnly if !is_local_endpoint(llm_base_url) => return Ok(0),
        // Confirm gating is surfaced to the daemon/web; here we treat unconfirmed as skip.
        LlmPrivacy::Confirm => return Ok(0),
        _ => {}
    }
    let prompt = build_lint_prompt(index_md, sampled);
    let req = ChatRequest {
        messages: vec![ChatMessage { role: "user".into(), content: prompt }],
        model: String::new(), // daemon injects the configured model
    };
    let resp = llm.chat(&req)?;
    let ops = parse_lint_ops(&resp.content)?;
    if ops.is_empty() {
        return Ok(0);
    }
    let op_id = op_id_for_lint(now_ms, &resp.content);
    commit_file_ops(db, paths, &op_id, "lint", &ops, None, now_ms)?;
    Ok(ops.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::llm::{ChatRequest, ChatResponse, LlmClient};
    use crate::paths::Paths;
    use tempfile::tempdir;

    struct FakeLlm(String);
    impl LlmClient for FakeLlm {
        fn chat(&self, _req: &ChatRequest) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse { content: self.0.clone() })
        }
    }

    #[test]
    fn prompt_includes_index_and_pages() {
        let p = build_lint_prompt("root index", &[("a.md".into(), "alpha".into())]);
        assert!(p.contains("root index"));
        assert!(p.contains("a.md"));
    }

    #[test]
    fn parse_lint_ops_reads_json() {
        let ops = parse_lint_ops(r#"[{"op":"append","path":"log.md","content":"lint note"}]"#).unwrap();
        assert_eq!(ops.len(), 1);
    }

    #[test]
    fn run_lint_disabled_privacy_skips_llm() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mut db = Db::open_in_memory().unwrap();
        let n = run_lint(&mut db, &paths, None, "disabled", "", "idx", &[], 1000).unwrap();
        assert_eq!(n, 0, "disabled privacy => no LLM pass, zero ops");
    }

    #[test]
    fn run_lint_applies_ops_via_journal() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mut db = Db::open_in_memory().unwrap();
        let json = "[{\"op\":\"append\",\"path\":\"log.md\",\"content\":\"## lint fix\"}]";
        let llm = FakeLlm(json.to_string());
        let n = run_lint(
            &mut db,
            &paths,
            Some(&llm),
            "redact",
            "https://api.example.com",
            "idx",
            &[("a.md".into(), "body".into())],
            1000,
        ).unwrap();
        assert_eq!(n, 1);
        let log = std::fs::read_to_string(paths.wiki_dir().join("log.md")).unwrap();
        assert!(log.contains("## lint fix"));
    }
}
