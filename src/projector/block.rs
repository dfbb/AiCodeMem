//! Managed sentinel block: write/replace the aicodemem-owned region in a file.
//! Design doc §"受控区块机制" (lines 552–563).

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
pub fn write_managed_block(existing: Option<&str>, body: &str) -> String {
    let block = format!("{BEGIN}\n{body}\n{END}\n");

    match existing {
        None => block,
        Some(text) => {
            if let (Some(begin_pos), Some(end_pos)) = (text.find(BEGIN), text.find(END)) {
                // Replace the existing block (begin marker through end marker + newline).
                let after_end = end_pos + END.len();
                // Consume one trailing newline after END if present.
                let rest_start = if text[after_end..].starts_with('\n') {
                    after_end + 1
                } else {
                    after_end
                };
                let before = &text[..begin_pos];
                let after = &text[rest_start..];
                format!("{before}{block}{after}")
            } else {
                // No existing block — append.
                let mut out = text.to_string();
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('\n');
                out.push_str(&block);
                out
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_file_wraps_body_in_block() {
        let out = write_managed_block(None, "- lesson one");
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
        let out = write_managed_block(Some(&existing), "new body");
        assert!(out.contains("# my notes"));
        assert!(out.contains("keep me"));
        assert!(out.contains("trailing user text"));
        assert!(out.contains("new body"));
        assert!(!out.contains("old body"));
    }

    #[test]
    fn no_block_appends_one() {
        let existing = "# user file\nno managed block here";
        let out = write_managed_block(Some(existing), "body");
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
}
