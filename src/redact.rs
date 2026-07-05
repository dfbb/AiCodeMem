//! Central secret/credential redaction. One rule library shared by the LLM
//! send path, log-payload redaction, and embedding input. Matches are replaced
//! with `***REDACTED***`. Best-effort, not a secrecy guarantee (design doc
//! line 399): high-sensitivity projects should prefer `llm_privacy=local_only`
//! or `disabled` rather than trusting these regexes.
use once_cell::sync::Lazy;
use regex::Regex;

const PLACEHOLDER: &str = "***REDACTED***";

/// A single redaction rule. When `group` is `Some(n)`, only capture group `n`
/// is replaced (so `password=<secret>` keeps the `password=` prefix); when
/// `None`, the whole match is replaced.
struct Rule {
    re: Regex,
    group: Option<usize>,
}

static RULES: Lazy<Vec<Rule>> = Lazy::new(|| {
    vec![
        // Private key PEM block (multiline) — replace the entire block.
        Rule {
            re: Regex::new(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----").unwrap(),
            group: None,
        },
        // OpenAI-style keys: sk-... (also sk-proj-, sk-ant-) — 20+ token chars.
        Rule {
            re: Regex::new(r"sk-[A-Za-z0-9_-]{20,}").unwrap(),
            group: None,
        },
        // AWS access key id.
        Rule {
            re: Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").unwrap(),
            group: None,
        },
        // GitHub tokens: ghp_/gho_/ghu_/ghs_/ghr_ classic + github_pat_ fine-grained.
        Rule {
            re: Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b").unwrap(),
            group: None,
        },
        // Slack tokens: xoxb-/xoxp-/xoxs-/xoxa-.
        Rule {
            re: Regex::new(r"\bxox[bpsa]-[A-Za-z0-9-]{10,}\b").unwrap(),
            group: None,
        },
        // npm tokens.
        Rule {
            re: Regex::new(r"\bnpm_[A-Za-z0-9]{20,}\b").unwrap(),
            group: None,
        },
        // Bare JWTs (three base64url segments, header starts with eyJ).
        Rule {
            re: Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b").unwrap(),
            group: None,
        },
        // Bearer / OAuth token in an Authorization header or inline.
        Rule {
            re: Regex::new(r"(?i)bearer\s+([A-Za-z0-9._\-]{16,})").unwrap(),
            group: Some(1),
        },
        // password= / passwd: / secret= style field assignments.
        Rule {
            re: Regex::new(r#"(?i)(?:password|passwd|secret|client_secret|api[_-]?key|token)\s*[:=]\s*['"]?([^\s'"&]{4,})"#).unwrap(),
            group: Some(1),
        },
        // .env-style sensitive KEY=VALUE (key name contains a sensitive word).
        Rule {
            re: Regex::new(r"(?im)^[A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|APIKEY|API_KEY|ACCESS_KEY|PRIVATE_KEY)[A-Z0-9_]*\s*=\s*(\S+)").unwrap(),
            group: Some(1),
        },
        // DB connection string password: scheme://user:PASS@host
        Rule {
            re: Regex::new(r"([a-z][a-z0-9+.\-]*://[^:/\s]+:)([^@/\s]{3,})(@)").unwrap(),
            group: Some(2),
        },
    ]
});

/// Redact every known secret pattern in `input`, returning a new string.
pub fn redact(input: &str) -> String {
    let mut out = input.to_string();
    for rule in RULES.iter() {
        out = match rule.group {
            None => rule.re.replace_all(&out, PLACEHOLDER).into_owned(),
            Some(g) => rule
                .re
                .replace_all(&out, |caps: &regex::Captures| {
                    let whole = &caps[0];
                    let secret = &caps[g];
                    // Replace only the secret substring within the match.
                    whole.replacen(secret, PLACEHOLDER, 1)
                })
                .into_owned(),
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_openai_style_api_key() {
        let out = redact("here is my key sk-abcDEF012345678901234567890123 ok");
        assert!(out.contains("***REDACTED***"));
        assert!(!out.contains("sk-abcDEF012345678901234567890123"));
        assert!(out.contains("here is my key"), "surrounding text is preserved");
    }

    #[test]
    fn redacts_aws_access_key_id() {
        let out = redact("AKIAIOSFODNN7EXAMPLE is the id");
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(out.contains("***REDACTED***"));
    }

    #[test]
    fn redacts_bearer_token() {
        let out = redact("Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
        assert!(!out.contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"));
        assert!(out.contains("***REDACTED***"));
    }

    #[test]
    fn redacts_private_key_block() {
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----";
        let out = redact(pem);
        assert!(!out.contains("MIIEpAIBAAKCAQEA"));
        assert!(out.contains("***REDACTED***"));
    }

    #[test]
    fn redacts_password_and_secret_fields() {
        assert!(!redact("password=hunter2").contains("hunter2"));
        assert!(!redact("passwd: hunter2").contains("hunter2"));
        assert!(!redact("client_secret=abcd1234efgh").contains("abcd1234efgh"));
    }

    #[test]
    fn redacts_env_style_sensitive_keys() {
        let out = redact("DATABASE_TOKEN=zzzsecretvalue999\nHOME=/Users/x");
        assert!(!out.contains("zzzsecretvalue999"), "sensitive KEY=VALUE redacted");
        assert!(out.contains("/Users/x"), "non-sensitive KEY=VALUE untouched");
    }

    #[test]
    fn redacts_db_connection_string_password() {
        let out = redact("postgres://user:s3cretPass@db.host:5432/app");
        assert!(!out.contains("s3cretPass"));
        assert!(out.contains("***REDACTED***"));
    }

    #[test]
    fn redacts_github_slack_npm_and_jwt_tokens() {
        assert!(!redact("ghp_abcdefghij0123456789ABCDEFGHIJ01").contains("ghp_"));
        assert!(!redact("github_pat_11ABCDEFG0123456789_abcdefghij").contains("github_pat_"));
        assert!(!redact("xoxb-EXAMPLETOKEN0000000000").contains("xoxb-"));
        assert!(!redact("npm_abcdefghij0123456789abcdefghij0123").contains("npm_"));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.SflKxwRJSMeKKF2QT4fwpM";
        assert!(!redact(jwt).contains("SflKxwRJSMeKKF2QT4fwpM"));
    }

    #[test]
    fn leaves_ordinary_prose_untouched() {
        let s = "the build failed with a peer dependency conflict in npm";
        assert_eq!(redact(s), s);
    }
}
