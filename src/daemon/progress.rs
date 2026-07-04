//! ASCII color scan-progress output. Color is applied only when enabled (TTY or
//! forced); non-TTY degrades to plain text.
pub struct ClientProgress {
    pub client: String,
    pub done: usize,
    pub total: usize,
    pub ingested: usize,
    pub new: usize,
    pub experimental: bool,
}

const CYAN: &str = "\x1b[36m";
const GREEN: &str = "\x1b[32m";
const BRIGHT_GREEN: &str = "\x1b[92m";
const YELLOW: &str = "\x1b[33m";
const GREY: &str = "\x1b[90m";
const RESET: &str = "\x1b[0m";

fn bar(done: usize, total: usize, width: usize, color: bool) -> String {
    let filled = if total == 0 { width } else { (done * width) / total.max(1) };
    let filled = filled.min(width);
    let full = "█".repeat(filled);
    let empty = "░".repeat(width - filled);
    if color {
        format!("{GREEN}{full}{GREY}{empty}{RESET}")
    } else {
        format!("{full}{empty}")
    }
}

pub fn render_progress_line(p: &ClientProgress, color: bool) -> String {
    let name = if color { format!("{CYAN}{:<11}{RESET}", p.client) } else { format!("{:<11}", p.client) };
    let ingested = if color { format!("{YELLOW}ingested {}{RESET}", p.ingested) } else { format!("ingested {}", p.ingested) };
    let new = if color { format!("{BRIGHT_GREEN}new {}{RESET}", p.new) } else { format!("new {}", p.new) };
    let exp = if p.experimental {
        if color { format!("  {GREY}(experimental){RESET}") } else { "  (experimental)".to_string() }
    } else { String::new() };
    format!("  {name}  {}  {}/{} sessions  {ingested}  ·  {new}{exp}",
        bar(p.done, p.total, 20, color), p.done, p.total)
}

pub fn render_summary(total: usize, ingested: usize, new: usize, secs: f64, color: bool) -> String {
    let check = if color { format!("{GREEN}✓{RESET}") } else { "✓".to_string() };
    format!("  {check} scan done  {total} sessions  ·  {ingested} ingested  ·  {new} new  ·  {secs:.1}s")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_line_no_color_is_plain() {
        let p = ClientProgress { client: "codex".into(), done: 18, total: 18, ingested: 5, new: 0, experimental: false };
        let line = render_progress_line(&p, false);
        assert!(line.contains("codex"));
        assert!(line.contains("18/18"));
        assert!(line.contains("ingested 5"));
        assert!(!line.contains('\x1b'), "no ANSI codes when color=false");
    }

    #[test]
    fn progress_line_color_has_ansi() {
        let p = ClientProgress { client: "codex".into(), done: 1, total: 2, ingested: 0, new: 0, experimental: false };
        let line = render_progress_line(&p, true);
        assert!(line.contains('\x1b'), "ANSI codes present when color=true");
    }

    #[test]
    fn experimental_marker_shown() {
        let p = ClientProgress { client: "opencode".into(), done: 1, total: 2, ingested: 0, new: 0, experimental: true };
        assert!(render_progress_line(&p, false).contains("experimental"));
    }

    #[test]
    fn summary_renders_counts() {
        let s = render_summary(81, 19, 4, 2.3, false);
        assert!(s.contains("81"));
        assert!(s.contains("19"));
        assert!(s.contains("2.3"));
    }
}
