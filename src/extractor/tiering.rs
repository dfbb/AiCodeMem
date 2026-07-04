//! Signal tiering: decide how much LLM budget a session earns before any token
//! is spent. Most low-signal sessions fall into skip/light; only sessions with
//! real experience value (negative signals, dense signals, or a cross-session
//! high-frequency pitfall) earn a full ingest. See design doc lines 372–382.
use crate::config::ExtractSettings;
use crate::extractor::signals::Signal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestTier {
    /// No LLM call: just record the cursor and mark ingested (reflect-style zero cost).
    Skip,
    /// Single lightweight LLM pass: update the source summary page + index/log only.
    Light,
    /// Full ingest: overlap detection, multi-page updates, pitfall promotion, cross-links.
    Full,
}

/// Decide the ingest tier. `has_high_freq_negative` is precomputed upstream from
/// the cross-session `signals` frequency (plan 03). Precedence: Full wins over
/// Skip, so a lone negative signal always forces Full.
pub fn decide_tier(
    signals: &[Signal],
    has_high_freq_negative: bool,
    cfg: &ExtractSettings,
) -> IngestTier {
    let has_negative = signals.iter().any(|s| s.kind.is_negative());
    let count = signals.len() as u32;

    if has_negative || has_high_freq_negative || count >= cfg.ingest_tier_full_min_signals {
        return IngestTier::Full;
    }
    if count <= cfg.ingest_tier_skip_max_signals {
        return IngestTier::Skip;
    }
    IngestTier::Light
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ExtractSettings;
    use crate::extractor::signals::{Signal, SignalKind};

    fn sig(kind: SignalKind) -> Signal {
        Signal::for_test(kind)   // plan 03 provides a test constructor
    }

    #[test]
    fn empty_session_is_skip() {
        let cfg = ExtractSettings::default(); // skip_max=0, full_min=4
        assert!(matches!(decide_tier(&[], false, &cfg), IngestTier::Skip));
    }

    #[test]
    fn any_negative_signal_forces_full() {
        let cfg = ExtractSettings::default();
        let signals = vec![sig(SignalKind::Rejection)];
        assert!(matches!(decide_tier(&signals, false, &cfg), IngestTier::Full));
    }

    #[test]
    fn dense_positive_signals_are_full() {
        let cfg = ExtractSettings::default();
        let signals = vec![
            sig(SignalKind::RepeatedCommand),
            sig(SignalKind::RepeatedCommand),
            sig(SignalKind::ErrorThenFix),
            sig(SignalKind::ErrorThenFix),
        ];
        assert!(matches!(decide_tier(&signals, false, &cfg), IngestTier::Full));
    }

    #[test]
    fn few_positive_signals_are_light() {
        let cfg = ExtractSettings::default();
        let signals = vec![sig(SignalKind::RepeatedCommand), sig(SignalKind::ErrorThenFix)];
        assert!(matches!(decide_tier(&signals, false, &cfg), IngestTier::Light));
    }

    #[test]
    fn high_freq_negative_forces_full_even_when_few() {
        let cfg = ExtractSettings::default();
        let signals = vec![sig(SignalKind::RepeatedCommand)];
        assert!(matches!(decide_tier(&signals, true, &cfg), IngestTier::Full));
    }
}
