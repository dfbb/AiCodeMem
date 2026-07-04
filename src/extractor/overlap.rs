//! Overlap grade for write-time dedup (design doc lines 428–438). The LLM
//! scores each candidate upsert against existing pages on five dimensions
//! (problem statement / root cause / solution / files involved / prevention
//! rule) and reports the grade; the daemon acts on it: High = update the
//! existing page in place, Moderate = create but flag for lint merge,
//! Low = create normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlap {
    /// 4–5 dimensions match an existing page: update it in place.
    High,
    /// 2–3 dimensions: create the page, flag the overlap for Lint.
    Moderate,
    /// 0–1 dimensions: create normally.
    Low,
}

/// Lenient parse of the LLM's `overlap` field. Unknown values map to `Low`
/// so a garbled grade never redirects a write onto an existing page.
pub fn parse_overlap(s: &str) -> Overlap {
    match s.trim().to_ascii_lowercase().as_str() {
        "high" => Overlap::High,
        "moderate" => Overlap::Moderate,
        _ => Overlap::Low,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_grades_case_insensitively() {
        assert_eq!(parse_overlap("high"), Overlap::High);
        assert_eq!(parse_overlap("HIGH"), Overlap::High);
        assert_eq!(parse_overlap("moderate"), Overlap::Moderate);
        assert_eq!(parse_overlap(" low "), Overlap::Low);
    }

    #[test]
    fn unknown_grade_is_low() {
        // Lenient on purpose: a garbled grade must never redirect a write
        // onto an existing page.
        assert_eq!(parse_overlap("extreme"), Overlap::Low);
        assert_eq!(parse_overlap(""), Overlap::Low);
    }
}
