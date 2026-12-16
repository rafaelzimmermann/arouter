//! Text-level detectors. Results contain categories only, never matched text.
//! Patterns are static; no per-request compilation or external services.
use crate::config::SecurityConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    ApiKey,
    CloudCredential,
    Token,
    PrivateKey,
    Password,
    ConnectionString,
    Authorization,
    HighEntropy,
}

impl Category {
    /// Fixed Prometheus `reason` label (`arouter_security_blocked_total`).
    /// Values are part of the metric contract — never payload-derived.
    pub const fn as_str(self) -> &'static str {
        match self {
            Category::ApiKey => "api_key",
            Category::CloudCredential => "cloud_credential",
            Category::Token => "token",
            Category::PrivateKey => "private_key",
            Category::Password => "password",
            Category::ConnectionString => "connection_string",
            Category::Authorization => "authorization",
            Category::HighEntropy => "high_entropy",
        }
    }
}

/// Ignore only a complete placeholder, not a string containing one.
pub fn is_placeholder(value: &str) -> bool {
    let v = value.trim().trim_matches(['\'', '"']);
    matches!(v, "<REDACTED>" | "<redacted>" | "[REDACTED]" | "***")
        || (v.starts_with("${")
            && v.ends_with('}')
            && v[2..v.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && v.len() > 3)
}

fn populated(v: &str) -> bool {
    !v.trim().trim_matches(['\'', '"']).is_empty() && !is_placeholder(v)
}

fn secret_field(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(key.as_str(), "password" | "passwd" | "pwd") || key.ends_with("_password")
}

fn cloud_field(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "aws_secret_access_key" | "aws_session_token" | "accountkey" | "private_key_id"
    )
}

/// Scan an individual text value (or object key). `field` is its JSON
/// field name when available, never retained in the result. Cloud rules
/// follow detect_api_keys; authorization rules follow detect_tokens.
pub fn detect(text: &str, field: Option<&str>, cfg: &SecurityConfig) -> Option<Category> {
    if !cfg.enabled {
        return None;
    }
    if let Some(key) = field {
        if cfg.detect_passwords && secret_field(key) && populated(text) {
            return Some(Category::Password);
        }
        if cfg.detect_api_keys && cloud_field(key) && populated(text) {
            return Some(Category::CloudCredential);
        }
    }
    if cfg.detect_private_keys
        && [
            "-----BEGIN PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----BEGIN EC PRIVATE KEY-----",
            "-----BEGIN DSA PRIVATE KEY-----",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "-----BEGIN ENCRYPTED PRIVATE KEY-----",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    {
        return Some(Category::PrivateKey);
    }
    let entropy_eligible = cfg.detect_high_entropy
        && field.is_some_and(|key| {
            let key = key.to_ascii_lowercase();
            key.contains("secret") || key.contains("token")
        });
    // Split only at non-token characters; never discard an entire line
    // because a placeholder occurs elsewhere on it.
    for token in text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-')) {
        if cfg.detect_api_keys {
            for (prefix, min) in [
                ("sk-ant-", 40),
                ("sk-proj-", 40),
                ("sk-svcacct-", 40),
                ("sk-", 32),
                ("AIza", 35),
            ] {
                if let Some(tail) = token.strip_prefix(prefix) {
                    if tail.len() >= min {
                        return Some(Category::ApiKey);
                    }
                    // A specific prefix must not fall through to generic sk-.
                    break;
                }
            }
            if ["AKIA", "ASIA"].iter().any(|p| token.starts_with(p))
                && token.len() == 20
                && token
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Some(Category::CloudCredential);
            }
        }
        if cfg.detect_tokens
            && [
                ("ghp_", 36),
                ("gho_", 36),
                ("ghu_", 36),
                ("ghs_", 36),
                ("ghr_", 36),
                ("github_pat_", 40),
                ("glpat-", 20),
                ("xoxb-", 20),
                ("xoxp-", 20),
                ("xoxa-", 20),
                ("xoxr-", 20),
            ]
            .iter()
            .any(|(prefix, min)| {
                token
                    .strip_prefix(prefix)
                    .is_some_and(|tail| tail.len() >= *min)
            })
        {
            return Some(Category::Token);
        }
        if entropy_eligible && token.len() >= 32 && token.len() <= 256 && entropy(token) >= 4.5 {
            return Some(Category::HighEntropy);
        }
    }
    // Assignment context handles pasted configuration and environment variables.
    for (i, _) in text.match_indices(['=', ':']) {
        // Fixed-size lookbehind/lookahead keeps each separator O(1),
        // even for adversarial repeated assignments without whitespace.
        let mut start = i.saturating_sub(256);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        let prefix = text[start..i].trim_end().trim_end_matches(['\'', '"']);
        let key = prefix
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or("");
        let category = if cfg.detect_passwords && secret_field(key) {
            Some(Category::Password)
        } else if cfg.detect_api_keys && cloud_field(key) {
            Some(Category::CloudCredential)
        } else {
            None
        };
        if let Some(category) = category {
            let rest = &text[i + 1..];
            let mut end = rest.len().min(4096);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            // A truncated assignment is conservatively a match, never a
            // placeholder exemption; T3 bounds total inspected input.
            let value = assignment_value(&rest[..end]);
            let window = rest[..end].trim_start();
            let complete =
                if let Some(quote) = window.chars().next().filter(|c| matches!(c, '\'' | '"')) {
                    window[1..].contains(quote)
                } else {
                    window
                        .chars()
                        .any(|c| c.is_whitespace() || matches!(c, ';' | ',' | '#'))
                };
            if (rest.len() > end && !complete) || populated(value) {
                return Some(category);
            }
        }
    }
    if cfg.detect_tokens {
        let mut words = text
            .split(|c: char| c.is_whitespace() || matches!(c, ':' | '\'' | '"' | ',' | ';'))
            .filter(|s| !s.is_empty())
            .peekable();
        let mut previous = "";
        while let Some(word) = words.next() {
            let scheme = word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic");
            if scheme {
                if let Some(value) = words.peek() {
                    let context = previous.eq_ignore_ascii_case("authorization")
                        || field.is_some_and(|k| k.eq_ignore_ascii_case("authorization"));
                    let shape = value
                        .bytes()
                        .any(|b| b.is_ascii_digit() || b"-._~+/=".contains(&b));
                    if (context || shape)
                        && populated(value)
                        && (context || value.len() >= 8)
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
                    {
                        return Some(Category::Authorization);
                    }
                }
            }
            previous = word;
        }
    }
    if cfg.detect_connection_strings {
        for scheme in [
            "postgres://",
            "postgresql://",
            "mysql://",
            "mongodb://",
            "mongodb+srv://",
            "redis://",
            "rediss://",
            "mssql://",
        ] {
            for (_, rest) in text
                .match_indices(scheme)
                .map(|(i, s)| (i, &text[i + s.len()..]))
            {
                let authority = rest
                    .split(['/', '?', '#', ' ', '\n', '\'', '"'])
                    .next()
                    .unwrap_or("");
                if let Some((info, _)) = authority.rsplit_once('@') {
                    if info
                        .split_once(':')
                        .is_some_and(|(_, password)| populated(password))
                    {
                        return Some(Category::ConnectionString);
                    }
                }
            }
        }
    }
    None
}

// Extract only the assigned value so comments and later assignments do not
// turn an explicit placeholder into a match. Continue scanning every separator.
fn assignment_value(rest: &str) -> &str {
    let rest = rest.trim_start();
    if let Some(quote) = rest.chars().next().filter(|c| matches!(c, '\'' | '"')) {
        let rest = &rest[1..];
        return rest.split(quote).next().unwrap_or("");
    }
    rest.split(|c: char| c.is_whitespace() || matches!(c, ';' | ',' | '#'))
        .next()
        .unwrap_or("")
}

fn entropy(text: &str) -> f64 {
    let mut counts = [0usize; 256];
    for b in text.bytes() {
        counts[b as usize] += 1;
    }
    counts
        .iter()
        .filter(|n| **n > 0)
        .map(|n| {
            let p = *n as f64 / text.len() as f64;
            -p * p.log2()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_assignments_and_short_auth() {
        let cfg = SecurityConfig::default();
        let separators = "=:".repeat(500_000);
        assert_eq!(detect(&separators, None, &cfg), None);
        let assignments = "password=${PASSWORD};".repeat(10_000);
        assert_eq!(detect(&assignments, None, &cfg), None);
        for (text, field) in [
            ("Authorization:Basic dTpw", None),
            ("Basic dTpw", Some("authorization")),
            ("Authorization: Bearer x", None),
        ] {
            assert_eq!(detect(text, field, &cfg), Some(Category::Authorization));
        }
        assert_eq!(detect("Basic dTpw", None, &cfg), None);
    }

    #[test]
    fn review_regressions() {
        let cfg = SecurityConfig::default();
        for text in [
            "Explain basic authentication",
            "Bearer authentication",
            "password='<REDACTED>' # comment",
        ] {
            assert_eq!(detect(text, None, &cfg), None, "{text}");
        }
        for text in [
            "-H 'Authorization: Bearer abcdefghijkl'",
            "Authorization:Bearer abcdefghijkl",
        ] {
            assert_eq!(
                detect(text, None, &cfg),
                Some(Category::Authorization),
                "{text}"
            );
        }
        assert_eq!(
            detect("Bearer abcdefghijkl", Some("authorization"), &cfg),
            Some(Category::Authorization)
        );
        for text in [
            "Use DB_PASSWORD=synthetic",
            "password: abc=def",
            "POSTGRES_PASSWORD=synthetic",
            "password='<REDACTED>' password=synthetic",
            "password=changeme",
        ] {
            assert_eq!(detect(text, None, &cfg), Some(Category::Password), "{text}");
        }
    }

    #[test]
    fn prefix_thresholds_and_flags() {
        for (prefix, min, category) in [
            ("sk-ant-", 40, Category::ApiKey),
            ("sk-proj-", 40, Category::ApiKey),
            ("sk-svcacct-", 40, Category::ApiKey),
            ("sk-", 32, Category::ApiKey),
            ("AIza", 35, Category::ApiKey),
            ("ghp_", 36, Category::Token),
            ("gho_", 36, Category::Token),
            ("ghu_", 36, Category::Token),
            ("ghs_", 36, Category::Token),
            ("ghr_", 36, Category::Token),
            ("github_pat_", 40, Category::Token),
            ("glpat-", 20, Category::Token),
            ("xoxb-", 20, Category::Token),
            ("xoxp-", 20, Category::Token),
            ("xoxa-", 20, Category::Token),
            ("xoxr-", 20, Category::Token),
        ] {
            let mut cfg = SecurityConfig::default();
            for len in [0, min - 1, min] {
                let text = format!("{prefix}{}", "a".repeat(len));
                assert_eq!(
                    detect(&text, None, &cfg),
                    (len == min).then_some(category),
                    "{prefix}/{len}"
                );
            }
            cfg.detect_api_keys = false;
            cfg.detect_tokens = false;
            assert_eq!(
                detect(&format!("{prefix}{}", "a".repeat(min)), None, &cfg),
                None
            );
        }
        let cfg = SecurityConfig {
            detect_passwords: false,
            detect_private_keys: false,
            detect_connection_strings: false,
            detect_tokens: false,
            detect_api_keys: false,
            ..SecurityConfig::default()
        };
        for text in [
            "password=synthetic",
            "-----BEGIN PRIVATE KEY-----",
            "postgres://u:p@db",
            "Authorization: Bearer abcdefghijkl",
            "AKIAABCDEFGHIJKLMNOP",
        ] {
            assert_eq!(detect(text, None, &cfg), None);
        }
    }

    #[test]
    fn synthetic_categories() {
        let cfg = SecurityConfig::default();
        for (text, category) in [
            (format!("sk-proj-{}", "a".repeat(48)), Category::ApiKey),
            ("AKIAABCDEFGHIJKLMNOP".into(), Category::CloudCredential),
            (format!("ghp_{}", "a".repeat(36)), Category::Token),
            (
                "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
                Category::PrivateKey,
            ),
            (
                "export DB_PASSWORD=synthetic-password".into(),
                Category::Password,
            ),
            (
                "postgres://user:synthetic-password@db/test".into(),
                Category::ConnectionString,
            ),
            (
                "Bearer synthetic-token-12345".into(),
                Category::Authorization,
            ),
        ] {
            assert_eq!(detect(&text, None, &cfg), Some(category));
        }
    }

    #[test]
    fn placeholders_and_questions() {
        let cfg = SecurityConfig::default();
        for text in [
            "How do I reset my password?",
            "Bearer ${API_TOKEN}",
            "password=<REDACTED>",
            "password=${PASSWORD}",
        ] {
            assert_eq!(detect(text, None, &cfg), None);
        }
        let text = format!("<REDACTED> sk-proj-{}", "a".repeat(48));
        assert_eq!(detect(&text, None, &cfg), Some(Category::ApiKey));
        assert_eq!(detect("<REDACTED>", Some("password"), &cfg), None);
        assert_eq!(
            detect("synthetic", Some("password"), &cfg),
            Some(Category::Password)
        );
    }

    #[test]
    fn switches_and_contextual_entropy() {
        let mut cfg = SecurityConfig::default();
        let key = format!("sk-proj-{}", "a".repeat(48));
        cfg.detect_api_keys = false;
        assert_eq!(detect(&key, None, &cfg), None);
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        assert_eq!(detect(value, Some("secret"), &cfg), None);
        cfg.detect_high_entropy = true;
        assert_eq!(
            detect(value, Some("secret"), &cfg),
            Some(Category::HighEntropy)
        );
        assert_eq!(detect(value, None, &cfg), None);
        cfg.enabled = false;
        assert_eq!(detect("password=synthetic", None, &cfg), None);
    }
}
