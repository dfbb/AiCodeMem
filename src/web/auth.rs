//! Bearer-token auth. The web key logs in and mints an in-memory session token.
//! No cookies — the token travels only in the Authorization header.
//! Sessions expire after a TTL and are purged lazily on verify; repeated login
//! failures trigger a temporary lockout to slow brute force / DoS on the key.
use subtle::ConstantTimeEq;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const LOCKOUT_THRESHOLD: u32 = 5;
const LOCKOUT_WINDOW: Duration = Duration::from_secs(60);

pub struct Auth {
    web_token: String,
    ttl: Duration,
    lockout_window: Duration,
    sessions: Mutex<HashMap<String, Instant>>,
    /// (consecutive failures, time of last failure)
    failures: Mutex<(u32, Option<Instant>)>,
}

impl Auth {
    pub fn new(web_token: String) -> Self {
        Self::with_limits(web_token, SESSION_TTL, LOCKOUT_WINDOW)
    }

    /// Injectable TTL/lockout for tests; production goes through `new`.
    pub fn with_limits(web_token: String, ttl: Duration, lockout_window: Duration) -> Self {
        Self {
            web_token,
            ttl,
            lockout_window,
            sessions: Mutex::new(HashMap::new()),
            failures: Mutex::new((0, None)),
        }
    }

    /// Exchange the web key for a fresh session token. None if the key is
    /// wrong or the caller is locked out after repeated failures.
    pub fn login(&self, key: &str) -> Option<String> {
        {
            let failures = self.failures.lock().unwrap();
            if failures.0 >= LOCKOUT_THRESHOLD {
                if let Some(last) = failures.1 {
                    if last.elapsed() < self.lockout_window {
                        return None;
                    }
                }
            }
        }
        if key.as_bytes().ct_eq(self.web_token.as_bytes()).unwrap_u8() == 0 {
            let mut failures = self.failures.lock().unwrap();
            failures.0 = failures.0.saturating_add(1);
            failures.1 = Some(Instant::now());
            return None;
        }
        *self.failures.lock().unwrap() = (0, None);
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).ok()?;
        let token = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        self.sessions.lock().unwrap().insert(token.clone(), Instant::now());
        Some(token)
    }

    pub fn verify(&self, token: &str) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        let ttl = self.ttl;
        sessions.retain(|_, created| created.elapsed() < ttl);
        // Constant-time scan: same comparison cost whether or not any key matches.
        sessions.keys().fold(false, |acc, k| {
            acc | (k.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1)
        })
    }

    /// Invalidate a session token. Returns true if it existed.
    pub fn logout(&self, token: &str) -> bool {
        self.sessions.lock().unwrap().remove(token).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_with_correct_key_issues_verifiable_token() {
        let auth = Auth::new("web-secret".into());
        assert!(auth.login("wrong").is_none());
        let token = auth.login("web-secret").unwrap();
        assert!(auth.verify(&token));
        assert!(!auth.verify("bogus"));
    }

    #[test]
    fn bearer_prefix_is_stripped_by_caller_not_here() {
        let auth = Auth::new("k".into());
        let t = auth.login("k").unwrap();
        // verify takes the raw token, not the "Bearer " prefix
        assert!(auth.verify(&t));
    }

    #[test]
    fn expired_session_is_rejected() {
        let auth = Auth::with_limits("k".into(), Duration::ZERO, LOCKOUT_WINDOW);
        let t = auth.login("k").unwrap();
        assert!(!auth.verify(&t), "zero TTL expires the token immediately");
    }

    #[test]
    fn logout_invalidates_token() {
        let auth = Auth::new("k".into());
        let t = auth.login("k").unwrap();
        assert!(auth.logout(&t));
        assert!(!auth.verify(&t));
        assert!(!auth.logout(&t), "second logout is a no-op");
    }

    #[test]
    fn repeated_failures_lock_out_even_the_correct_key() {
        let auth = Auth::new("k".into());
        for _ in 0..LOCKOUT_THRESHOLD {
            assert!(auth.login("wrong").is_none());
        }
        assert!(auth.login("k").is_none(), "locked out during the window");
    }

    #[test]
    fn lockout_expires_after_window() {
        let auth = Auth::with_limits("k".into(), SESSION_TTL, Duration::ZERO);
        for _ in 0..LOCKOUT_THRESHOLD {
            assert!(auth.login("wrong").is_none());
        }
        assert!(auth.login("k").is_some(), "zero window ends the lockout immediately");
    }
}
