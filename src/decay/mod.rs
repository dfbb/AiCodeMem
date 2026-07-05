//! Pure-time memory decay. No access tracking: score depends only on page age.
pub mod sweep;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Tier { Working, Episodic, Semantic, Procedural }

impl Tier {
    pub fn parse(s: &str) -> Tier {
        match s.trim() {
            "working" => Tier::Working,
            "semantic" => Tier::Semantic,
            "procedural" => Tier::Procedural,
            _ => Tier::Episodic, // default incl. "episodic" and unknowns
        }
    }
    /// Only volatile tiers participate in forget-sweep.
    pub fn decays(&self) -> bool {
        matches!(self, Tier::Working | Tier::Episodic)
    }
}

pub struct PageMeta {
    pub tier: Tier,
    pub pinned: bool,
    pub updated_at_ms: i64,
}

/// retention_score = salience · exp(−λ · age_days).
pub fn retention_score(salience: f64, lambda: f64, age_days: f64) -> f64 {
    salience * (-lambda * age_days).exp()
}

pub fn age_days(updated_at_ms: i64, now_ms: i64) -> f64 {
    (now_ms.saturating_sub(updated_at_ms) as f64) / 86_400_000.0
}

/// Parse the leading `---`-fenced YAML frontmatter. Missing fields fall back:
/// tier→episodic, pinned→false, updated_at→file mtime.
pub fn parse_frontmatter(md: &str, file_mtime_ms: i64) -> PageMeta {
    let mut tier = Tier::Episodic;
    let mut pinned = false;
    let mut updated_at_ms = file_mtime_ms;
    if let Some(rest) = md.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            let yaml = &rest[..end];
            for line in yaml.lines() {
                let line = line.trim();
                if let Some(val) = line.strip_prefix("tier:") {
                    tier = Tier::parse(val.trim().trim_matches('"').trim_matches('\''));
                } else if let Some(val) = line.strip_prefix("pinned:") {
                    pinned = val.trim() == "true";
                } else if let Some(val) = line.strip_prefix("updated_at:") {
                    if let Ok(n) = val.trim().parse::<i64>() {
                        updated_at_ms = n;
                    }
                }
            }
        }
    }
    PageMeta { tier, pinned, updated_at_ms }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_parse_and_decays() {
        assert!(matches!(Tier::parse("episodic"), Tier::Episodic));
        assert!(matches!(Tier::parse("unknown"), Tier::Episodic)); // default
        assert!(Tier::Episodic.decays());
        assert!(Tier::Working.decays());
        assert!(!Tier::Semantic.decays());
        assert!(!Tier::Procedural.decays());
    }

    #[test]
    fn retention_decays_with_age() {
        let fresh = retention_score(1.0, 0.02, 0.0);
        let old = retention_score(1.0, 0.02, 100.0);
        assert!((fresh - 1.0).abs() < 1e-9);
        assert!(old < fresh);
        // ~35-day half-life at lambda 0.02: score at 35d ~ 0.5
        assert!((retention_score(1.0, 0.02, 34.66) - 0.5).abs() < 0.02);
    }

    #[test]
    fn frontmatter_parses_tier_pinned_updated() {
        let md = "---\ntier: procedural\npinned: true\nupdated_at: 1700000000000\n---\nbody";
        let m = parse_frontmatter(md, 999);
        assert!(matches!(m.tier, Tier::Procedural));
        assert!(m.pinned);
        assert_eq!(m.updated_at_ms, 1700000000000);
    }

    #[test]
    fn frontmatter_falls_back_to_mtime() {
        let m = parse_frontmatter("no frontmatter here", 12345);
        assert!(matches!(m.tier, Tier::Episodic));
        assert!(!m.pinned);
        assert_eq!(m.updated_at_ms, 12345);
    }
}
