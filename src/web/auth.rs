//! Bearer-token auth. The web key logs in and mints an in-memory session token.
//! No cookies — the token travels only in the Authorization header.
use subtle::ConstantTimeEq;
use std::collections::HashSet;
use std::sync::Mutex;

pub struct Auth {
    web_token: String,
    sessions: Mutex<HashSet<String>>,
}

impl Auth {
    pub fn new(web_token: String) -> Self {
        Self { web_token, sessions: Mutex::new(HashSet::new()) }
    }

    /// Exchange the web key for a fresh session token. None if the key is wrong.
    pub fn login(&self, key: &str) -> Option<String> {
        if key.as_bytes().ct_eq(self.web_token.as_bytes()).unwrap_u8() == 0 {
            return None;
        }
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).ok()?;
        let token = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        self.sessions.lock().unwrap().insert(token.clone());
        Some(token)
    }

    pub fn verify(&self, token: &str) -> bool {
        self.sessions.lock().unwrap().contains(token)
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
}
