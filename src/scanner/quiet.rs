//! Quiet-period completion detection: JSONL sessions have no explicit end marker,
//! so a file idle for `quiet_period_secs` is treated as complete.
use crate::scanner::SessionState;

pub fn detect_state(mtime_ms: i64, now_ms: i64, quiet_period_secs: u64) -> SessionState {
    let idle_ms = now_ms.saturating_sub(mtime_ms);
    if idle_ms >= (quiet_period_secs as i64) * 1000 {
        SessionState::Complete
    } else {
        SessionState::InProgress
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::SessionState;

    #[test]
    fn recent_edit_is_in_progress() {
        assert_eq!(detect_state(1_000_000, 1_000_000 + 60_000, 14400), SessionState::InProgress);
    }

    #[test]
    fn stale_file_is_complete() {
        let now = 1_000_000 + 5 * 3600 * 1000;
        assert_eq!(detect_state(1_000_000, now, 14400), SessionState::Complete);
    }
}
