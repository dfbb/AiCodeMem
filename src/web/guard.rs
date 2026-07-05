//! Host allow-list (DNS-rebinding defense) + Origin check (CSRF defense).

/// Restrict to loopback-only origins. Must include port.
pub fn host_allowed(host: Option<&str>, port: u16) -> bool {
    match host {
        Some(h) => {
            h == format!("127.0.0.1:{port}")
                || h == format!("localhost:{port}")
                || h == format!("[::1]:{port}")
        }
        None => false,
    }
}

/// A missing Origin is allowed (curl / same-origin non-browser tools). A present
/// Origin must equal this service's origin.
pub fn origin_allowed(origin: Option<&str>, port: u16) -> bool {
    match origin {
        None => true,
        Some(o) => {
            o == format!("http://127.0.0.1:{port}")
                || o == format!("http://localhost:{port}")
                || o == format!("http://[::1]:{port}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_allow_list() {
        assert!(host_allowed(Some("127.0.0.1:7420"), 7420));
        assert!(host_allowed(Some("localhost:7420"), 7420));
        assert!(host_allowed(Some("[::1]:7420"), 7420));
        assert!(!host_allowed(Some("evil.com"), 7420));
        assert!(!host_allowed(Some("127.0.0.1:9999"), 7420));
        assert!(!host_allowed(None, 7420));
    }

    #[test]
    fn origin_allow_list() {
        assert!(origin_allowed(None, 7420), "curl / same-origin tools send no Origin");
        assert!(origin_allowed(Some("http://127.0.0.1:7420"), 7420));
        assert!(origin_allowed(Some("http://localhost:7420"), 7420));
        assert!(origin_allowed(Some("http://[::1]:7420"), 7420));
        assert!(!origin_allowed(Some("http://evil.com"), 7420));
    }
}
