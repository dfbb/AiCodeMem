//! Managed sentinel block: write/replace the aicodemem-owned region in a file.
//! Design doc §"受控区块机制" (lines 552–563).

use anyhow::{bail, Result};

pub const BEGIN: &str =
    "<!-- aicodemem:begin (generated — do not edit; source: ~/.aicodemem/wiki) -->";
pub const END: &str = "<!-- aicodemem:end -->";

/// Return true if `content` contains a managed block.
pub fn has_managed_block(content: &str) -> bool {
    content.contains(BEGIN) && content.contains(END)
}

/// Produce the new file content:
/// - If `existing` is `None`, return a fresh file containing only the block.
/// - If `existing` already contains a managed block, replace only the block body.
/// - If `existing` has no block, append one at the end.
///
/// These files are the USER's CLAUDE.md/AGENTS.md — on any malformed marker
/// state (END before BEGIN, e.g. after a manual edit) we refuse to write
/// rather than risk mangling hand-written content.
pub fn write_managed_block(existing: Option<&str>, body: &str) -> Result<String> {
    let block = format!("{BEGIN}\n{body}\n{END}\n");

    match existing {
        None => Ok(block),
        Some(text) => {
            if let (Some(begin_pos), Some(end_pos)) = (text.find(BEGIN), text.find(END)) {
                if end_pos < begin_pos {
                    bail!("malformed managed block: END marker appears before BEGIN — refusing to rewrite");
                }
                // Replace the existing block (begin marker through end marker + newline).
                let after_end = end_pos + END.len();
                // Consume one trailing newline (LF or CRLF) after END if present.
                let rest_start = if text[after_end..].starts_with("\r\n") {
                    after_end + 2
                } else if text[after_end..].starts_with('\n') {
                    after_end + 1
                } else {
                    after_end
                };
                let before = &text[..begin_pos];
                let after = &text[rest_start..];
                Ok(format!("{before}{block}{after}"))
            } else {
                // No existing block — append.
                let mut out = text.to_string();
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('\n');
                out.push_str(&block);
                Ok(out)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_file_wraps_body_in_block() {
        let out = write_managed_block(None, "- lesson one").unwrap();
        assert!(out.starts_with(BEGIN));
        assert!(out.trim_end().ends_with(END));
        assert!(out.contains("- lesson one"));
        assert!(has_managed_block(&out));
    }

    #[test]
    fn existing_file_replaces_only_the_block() {
        let existing = format!(
            "# my notes\nkeep me\n\n{BEGIN}\nold body\n{END}\n\ntrailing user text"
        );
        let out = write_managed_block(Some(&existing), "new body").unwrap();
        assert!(out.contains("# my notes"));
        assert!(out.contains("keep me"));
        assert!(out.contains("trailing user text"));
        assert!(out.contains("new body"));
        assert!(!out.contains("old body"));
    }

    #[test]
    fn no_block_appends_one() {
        let existing = "# user file\nno managed block here";
        let out = write_managed_block(Some(existing), "body").unwrap();
        assert!(out.contains("# user file"));
        assert!(out.contains("no managed block here"));
        assert!(has_managed_block(&out));
        assert!(out.contains("body"));
    }

    #[test]
    fn has_managed_block_false_when_absent() {
        assert!(!has_managed_block("no markers here"));
        assert!(!has_managed_block(BEGIN)); // only begin, no end
    }

    #[test]
    fn reversed_markers_are_rejected_not_mangled() {
        let broken = format!("user text\n{END}\nmiddle\n{BEGIN}\nmore user text");
        let err = write_managed_block(Some(&broken), "body").unwrap_err();
        assert!(err.to_string().contains("malformed managed block"));
    }

    #[test]
    fn crlf_newline_after_end_is_consumed() {
        let existing = format!("# notes\r\n{BEGIN}\nold\n{END}\r\ntrailing\r\n");
        let out = write_managed_block(Some(&existing), "new").unwrap();
        assert!(out.contains("# notes\r\n"), "user CRLF content untouched");
        assert!(out.contains("trailing\r\n"), "trailing user text kept once");
        assert!(!out.contains(&format!("{END}\n\r\n")), "no doubled newline after END");
        assert!(out.contains("new"));
        assert!(!out.contains("old\n"));
    }
}
