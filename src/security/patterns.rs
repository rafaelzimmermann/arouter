//! Gitleaks-aligned text-level detectors (based on Gitleaks v8.30 rule design).
//! Every rule extracts the candidate secret value and validates it against
//! character-class constraints, Shannon entropy floors, and global/per-rule
//! allowlists and stopwords so keywords, variable names, type annotations,
//! prose, and bare PEM headers never trigger without actual credential values.
//! Results carry the rule category and the exact matched secret value —
//! never surrounding text — so the redaction strategy can replace
//! precisely the credential and keep the rest of the payload intact.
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
    /// Fixed Prometheus `reason` label (`arouter_security_blocked_total`
    /// / `arouter_security_redacted_total`). Values are part of the
    /// metric contract — never payload-derived.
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

/// A confirmed detection: the rule category plus the exact matched
/// secret value (the credential itself, not the surrounding text).
/// The redaction strategy replaces every occurrence of `secret` with
/// the `[REDACTED]` placeholder; the block strategy only uses it for
/// gated diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub category: Category,
    pub secret: String,
}

impl Match {
    fn new(category: Category, secret: impl AsRef<str>) -> Self {
        Self {
            category,
            secret: secret.as_ref().to_owned(),
        }
    }
}

/// Global Gitleaks-aligned placeholder & non-secret allowlist on an extracted
/// value. Ignores only a complete placeholder/non-secret token, never an entire
/// surrounding text that happens to contain one.
pub fn is_placeholder(value: &str) -> bool {
    let v = value.trim().trim_matches(['\'', '"', '`']).trim();
    if v == "…" {
        return true;
    }
    if v.is_empty() {
        return false;
    }
    // Single-character repeated padding (`***`, `...`, `xxxx`, `aaaa...`, `000000`)
    if v.len() >= 3 {
        let first = v.as_bytes()[0];
        if v.bytes().all(|b| b.eq_ignore_ascii_case(&first)) {
            return true;
        }
    }
    // Shell, template, and config variable interpolations (`$VAR`, `${VAR}`,
    // `$(...)`, `{{...}}`, `${{...}}`, `%VAR%`, `@VAR@`, `env:VAR`)
    if is_variable_or_template_ref(v) {
        return true;
    }
    // Angle-bracketed documentation placeholders (`<REDACTED>`, `<API_KEY>`, `<your-key>`)
    if v.starts_with('<')
        && v.ends_with('>')
        && (3..=64).contains(&v.len())
        && v[1..v.len() - 1].bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/' | b' ')
        })
    {
        return true;
    }
    // File system paths (Gitleaks global allowlist)
    if is_file_path(v) {
        return true;
    }
    let lower = v.to_ascii_lowercase();
    // Gitleaks global stopwords
    if lower.contains("abcdefghijklmnopqrstuvwxyz")
        || lower == "014df517-39d1-4453-b7b3-9930c563627c"
    {
        return true;
    }
    if matches!(
        lower.as_str(),
        "[redacted]"
            | "(redacted)"
            | "redacted"
            | "***"
            | "..."
            | "null"
            | "none"
            | "nil"
            | "undefined"
            | "true"
            | "false"
            | "nan"
            | "todo"
            | "fixme"
            | "tbd"
            | "n/a"
            | "apikey"
            | "api_key"
            | "api-key"
            | "key"
            | "secret"
            | "secret_key"
            | "secret-key"
            | "client_secret"
            | "client-secret"
            | "token"
            | "access_token"
            | "access-token"
            | "auth_token"
            | "auth-token"
            | "bearer_token"
            | "bearer-token"
            | "refresh_token"
            | "api_token"
            | "password"
            | "passwd"
            | "pwd"
            | "passphrase"
            | "credential"
            | "credentials"
            | "creds"
            | "auth"
            | "authorization"
            | "bearer"
            | "basic"
            | "local"
            | "public-key"
            | "public_key"
            | "private-key"
            | "private_key"
            | "placeholder"
            | "example"
            | "dummy"
            | "sample"
            | "mock"
            | "fake"
            | "default"
            | "anonymous"
            | "unknown"
            | "empty"
            | "optional"
            | "required"
            | "string"
            | "str"
            | "&str"
            | "bool"
            | "boolean"
            | "int"
            | "integer"
            | "usize"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "i32"
            | "i64"
            | "f32"
            | "f64"
            | "number"
            | "float"
            | "object"
            | "array"
            | "any"
    ) {
        return true;
    }
    // Common documentation placeholder affixes (`YOUR_API_KEY`, `my-api-key`, `api_key_here`)
    if v.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && ([
            "your_", "your-", "my_", "my-", "insert_", "insert-", "replace_", "replace-", "enter_",
            "enter-", "put_",
        ]
        .iter()
        .any(|p| lower.starts_with(p))
            || [
                "_here",
                "-here",
                "_placeholder",
                "-placeholder",
                "_example",
                "-example",
            ]
            .iter()
            .any(|s| lower.ends_with(s)))
    {
        return true;
    }
    false
}

fn is_variable_or_template_ref(v: &str) -> bool {
    // `${VAR}` or `${env.VAR}`
    if v.starts_with("${")
        && v.ends_with('}')
        && v.len() > 3
        && v[2..v.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return true;
    }
    // `$VAR` or `$1`
    if let Some(rest) = v.strip_prefix('$') {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return true;
        }
        if rest.starts_with('(') && rest.ends_with(')') && rest.len() > 2 {
            return true;
        }
    }
    // `{{ ... }}` or `${{ ... }}`
    let tpl = v.strip_prefix('$').unwrap_or(v);
    if tpl.starts_with("{{") && tpl.ends_with("}}") && tpl.len() > 4 {
        return true;
    }
    // `%VAR%` or printf `%s`
    if v.starts_with('%')
        && v.ends_with('%')
        && v.len() > 2
        && v[1..v.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return true;
    }
    // `@VAR@`
    if v.starts_with('@')
        && v.ends_with('@')
        && v.len() > 2
        && v[1..v.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return true;
    }
    // `{0}` / `{}`
    if v.starts_with('{')
        && v.ends_with('}')
        && v.len() <= 4
        && v[1..v.len() - 1].bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    // `env:OPENROUTER_API_KEY`
    if let Some(rest) = v.strip_prefix("env:").or_else(|| v.strip_prefix("ENV:")) {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return true;
        }
    }
    false
}

fn is_file_path(v: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "/Users/", "/home/", "/etc/", "/var/", "/tmp/", "/usr/", "/opt/", "/bin/", "/run/",
        "/srv/", "./", "../", "~/",
    ];
    PREFIXES.iter().any(|p| v.starts_with(p))
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
}

/// Gitleaks `generic-api-key` allowlist (`^[a-zA-Z_.-]+$`): pure letters and
/// identifier separators without any digits or base64 symbols (`+`, `/`, `=`)
/// are words, variable names, or property paths — never generated API tokens.
fn is_identifier_only(v: &str) -> bool {
    !v.is_empty()
        && v.bytes()
            .all(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'.' | b'-'))
}

fn populated(v: &str) -> bool {
    let trimmed = v.trim().trim_matches(['\'', '"', '`']).trim();
    !trimmed.is_empty() && !is_placeholder(v)
}

fn secret_field(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    if matches!(
        key.as_str(),
        "password" | "passwd" | "pwd" | "passphrase" | "cleartextpassword"
    ) {
        return true;
    }
    if key.ends_with("_password") || key.ends_with("_passwd") {
        // Exclude boolean/policy/action/validation flags (`require_password`, `has_password`, etc.)
        const NON_SECRET_PREFIXES: &[&str] = &[
            "has_",
            "is_",
            "use_",
            "uses_",
            "require_",
            "requires_",
            "required_",
            "allow_",
            "allows_",
            "enable_",
            "enabled_",
            "disable_",
            "disabled_",
            "show_",
            "hide_",
            "reset_",
            "forgot_",
            "change_",
            "changed_",
            "update_",
            "validate_",
            "verify_",
            "verified_",
            "check_",
            "hash_",
            "hashed_",
            "min_",
            "max_",
            "empty_",
            "no_",
            "with_",
            "without_",
            "prompt_",
            "ask_",
            "confirm_",
            "save_",
            "remember_",
            "supports_",
            "need_",
            "needs_",
        ];
        return !NON_SECRET_PREFIXES.iter().any(|p| key.starts_with(p));
    }
    false
}

fn cloud_field(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "aws_secret_access_key" | "aws_session_token" | "accountkey" | "azure_client_secret"
    )
}

fn is_valid_cloud_secret_value(key: &str, raw: &str) -> bool {
    let v = raw.trim().trim_matches(['\'', '"', '`']).trim();
    let min_len = if key.eq_ignore_ascii_case("aws_secret_access_key") {
        32
    } else {
        24
    };
    v.len() >= min_len
        && !is_placeholder(v)
        && !is_identifier_only(v)
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
        && entropy(v) >= 3.3
}

fn is_valid_password_field_value(raw: &str) -> bool {
    let v = raw.trim();
    let unquoted = v.trim_matches(['\'', '"', '`']).trim();
    if unquoted.len() < 3 || !populated(v) {
        return false;
    }
    // Ignore UI labels / schema descriptions such as "Enter your password"
    if unquoted.contains(' ') {
        let lower = unquoted.to_ascii_lowercase();
        if lower.contains("password")
            || lower.contains("passwd")
            || lower.starts_with("enter ")
            || lower.starts_with("provide ")
            || lower.starts_with("specify ")
        {
            return false;
        }
    }
    true
}

fn is_valid_password_assignment_value(
    raw: &str,
    key: &str,
    sep: char,
    was_quoted: bool,
    line_prefix: &str,
) -> bool {
    let v = raw.trim().trim_matches(['\'', '"', '`']).trim();
    if !populated(v) {
        return false;
    }
    // Commented configuration examples often use a short noun phrase as the
    // value. Match the entire phrase so longer passphrases still get scanned.
    if was_quoted && line_prefix.trim_start().starts_with('#') {
        let mut words = v.split_ascii_whitespace();
        if let (Some(modifier), Some(noun), None) = (words.next(), words.next(), words.next()) {
            if ["the", "your", "example", "sample"]
                .iter()
                .any(|word| modifier.eq_ignore_ascii_case(word))
                && ["secret", "password", "passphrase"]
                    .iter()
                    .any(|word| noun.eq_ignore_ascii_case(word))
            {
                return false;
            }
        }
    }
    if was_quoted {
        return is_valid_password_field_value(v);
    }
    // Unquoted assignments in prose/code need stricter filtering so type
    // annotations (`password: &str`), variable bindings (`password = req.password`),
    // and short tokens (`password=x`) do not false-positive.
    if v.len() < 6 || v.eq_ignore_ascii_case(key) {
        return false;
    }
    if v.starts_with(['&', '*', ':', '=', '|', '(', '<', '[', '{', '!', '?'])
        || v.contains(['(', ')', '[', ']', '{', '}', '<', '>'])
        || v.contains("::")
        || v.contains("->")
        || v.contains("=>")
        || v.contains("||")
        || v.contains("&&")
    {
        return false;
    }
    // Dotted property lookup (`req.password`, `self.user.password`)
    if v.split('.').count() >= 2
        && v.split('.').all(|seg| {
            !seg.is_empty()
                && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !seg.bytes().next().unwrap().is_ascii_digit()
        })
    {
        return false;
    }
    // Code identifier referencing another `*_password` / `*_pwd` variable
    let lower = v.to_ascii_lowercase();
    if v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && (lower.ends_with("_password")
            || lower.ends_with("_passwd")
            || lower.ends_with("_pwd")
            || lower.ends_with("password"))
    {
        return false;
    }
    if sep == ':' {
        // Unquoted `:` inside function signatures, struct literals, or type declarations
        let lp = line_prefix.trim_start();
        if [
            "fn ",
            "pub fn ",
            "async fn ",
            "def ",
            "func ",
            "struct ",
            "class ",
            "interface ",
            "type ",
            "let ",
            "const ",
            "var ",
        ]
        .iter()
        .any(|kw| lp.starts_with(kw))
            || has_unclosed_code_delimiter(lp)
        {
            return false;
        }
    }
    true
}

fn has_unclosed_code_delimiter(s: &str) -> bool {
    let mut parens = 0i32;
    let mut braces = 0i32;
    for b in s.bytes() {
        match b {
            b'(' => parens += 1,
            b')' => parens = (parens - 1).max(0),
            b'{' => braces += 1,
            b'}' => braces = (braces - 1).max(0),
            _ => {}
        }
    }
    parens > 0 || braces > 0
}

fn is_entropy_eligible_field(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if k.ends_with("_tokens")
        || matches!(
            k.as_str(),
            "tokens"
                | "max_tokens"
                | "page_token"
                | "next_page_token"
                | "prev_page_token"
                | "continuation_token"
                | "sync_token"
                | "stop_token"
                | "bos_token"
                | "eos_token"
                | "pad_token"
                | "unk_token"
                | "csrf_token"
                | "token_type"
                | "token_url"
                | "token_uri"
                | "token_endpoint"
                | "secret_name"
                | "secret_id"
                | "secret_length"
                | "secret_size"
                | "public_key"
                | "primary_key"
                | "foreign_key"
                | "partition_key"
                | "sort_key"
                | "cache_key"
                | "routing_key"
                | "schema_key"
                | "idempotency_key"
                | "key_id"
                | "key_name"
                | "api_version"
                | "api_url"
                | "api_endpoint"
        )
    {
        return false;
    }
    k.contains("secret")
        || k.contains("token")
        || k == "apikey"
        || k == "api_key"
        || k.ends_with("_api_key")
        || k.ends_with("_apikey")
}

/// Gitleaks `private-key`: requires both `-----BEGIN ... PRIVATE KEY( BLOCK)?-----`
/// and a closing `-----END ... KEY( BLOCK)?-----` enclosing >= 64 base64 key-material
/// bytes with Shannon entropy >= 3.0, and no source-code string delimiters inside the
/// armor body. Bare PEM header literals in code, diffs, or prose never match.
fn has_private_key_block(text: &str) -> Option<std::ops::Range<usize>> {
    for (idx, _) in text.match_indices("-----") {
        let after_dashes = &text[idx + 5..];
        if after_dashes.len() < 20 || !starts_with_ignore_ascii_case(after_dashes, "BEGIN ") {
            continue;
        }
        let label_rest = &after_dashes[6..];
        let search_cap = label_rest.floor_char_boundary(label_rest.len().min(100));
        let Some(close_rel) = label_rest[..search_cap].find("-----") else {
            continue;
        };
        let label = label_rest[..close_rel].trim();
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'-'))
            || !(ends_with_ignore_ascii_case(label, "PRIVATE KEY")
                || ends_with_ignore_ascii_case(label, "PRIVATE KEY BLOCK"))
        {
            continue;
        }
        let body_start = idx + 5 + 6 + close_rel + 5;
        let tail = &text[body_start..];
        let window_end = tail.floor_char_boundary(tail.len().min(32 * 1024));
        let window = &tail[..window_end];
        // Locate matching `-----END ... KEY( BLOCK)?-----`
        let mut search_from = 0;
        while let Some(end_rel) = window[search_from..].find("-----") {
            let pos = search_from + end_rel;
            let after_end = &window[pos + 5..];
            if starts_with_ignore_ascii_case(after_end, "END ") {
                let end_label_rest = &after_end[4..];
                let end_cap = end_label_rest.floor_char_boundary(end_label_rest.len().min(100));
                if let Some(end_close) = end_label_rest[..end_cap].find("-----") {
                    let end_label = end_label_rest[..end_close].trim();
                    if end_label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'-'))
                        && (ends_with_ignore_ascii_case(end_label, "KEY")
                            || ends_with_ignore_ascii_case(end_label, "KEY BLOCK"))
                    {
                        if is_valid_pem_key_body(&window[..pos]) {
                            // span covers `-----BEGIN … -----` through the
                            // closing `-----END … KEY( BLOCK)?-----` so
                            // redaction removes exactly the armored block
                            let end = body_start + pos + 5 + 4 + end_close + 5;
                            return Some(idx..end);
                        }
                        break;
                    }
                }
            }
            search_from = pos + 5;
        }
    }
    None
}

fn is_valid_pem_key_body(body: &str) -> bool {
    // Source-code arrays/snippets containing multiple string literals have quotes,
    // backticks, or braces between markers; real PEM armor never does.
    if body
        .bytes()
        .any(|b| matches!(b, b'"' | b'\'' | b'`' | b'{' | b'}' | b'[' | b']' | b';'))
    {
        return false;
    }
    // Support both literal newlines and escaped `\n` / `\r` sequences.
    let normalized = if body.contains("\\n") || body.contains("\\r") {
        std::borrow::Cow::Owned(body.replace("\\r\\n", "\n").replace("\\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(body)
    };
    let mut counts = [0usize; 256];
    let mut total = 0usize;
    for raw_line in normalized.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Optional RFC 1421 / OpenPGP armor headers (`Proc-Type: 4,ENCRYPTED`, `DEK-Info: ...`)
        if line.contains(':')
            && line
                .split_once(':')
                .is_some_and(|(h, _)| h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        {
            continue;
        }
        // Reject ellipsis / placeholder lines (`MIIE...`, `<REDACTED>`)
        if !line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
        {
            return false;
        }
        for b in line.bytes() {
            counts[b as usize] += 1;
            total += 1;
        }
    }
    if total < 64 {
        return false;
    }
    let ent: f64 = counts
        .iter()
        .filter(|&&n| n > 0)
        .map(|&n| {
            let p = n as f64 / total as f64;
            -p * p.log2()
        })
        .sum();
    ent >= 3.0
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.is_char_boundary(s.len() - suffix.len())
        && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// Field-value rules only (no assignment/token/context scanning): does
/// the value of a secret-named field constitute a whole-value
/// credential? The redaction pass uses this to decide between
/// replacing an entire value and patching a secret embedded inside it
/// (e.g. tool arguments containing a `password` assignment).
pub(crate) fn field_value_match(text: &str, field: &str, cfg: &SecurityConfig) -> Option<Match> {
    if cfg.detect_passwords && secret_field(field) && is_valid_password_field_value(text) {
        return Some(Match::new(Category::Password, text));
    }
    if cfg.detect_api_keys && cloud_field(field) && is_valid_cloud_secret_value(field, text) {
        return Some(Match::new(Category::CloudCredential, text));
    }
    None
}

/// Scan an individual text value (or object key). `field` is its JSON
/// field name when available, never retained in the result. Cloud rules
/// follow detect_api_keys; authorization rules follow detect_tokens.
/// Returns the rule category and the exact matched secret value so the
/// caller can redact precisely the credential.
pub fn detect(text: &str, field: Option<&str>, cfg: &SecurityConfig) -> Option<Match> {
    if !cfg.enabled {
        return None;
    }
    if let Some(key) = field {
        if let Some(matched) = field_value_match(text, key, cfg) {
            return Some(matched);
        }
    }
    if cfg.detect_private_keys {
        if let Some(span) = has_private_key_block(text) {
            return Some(Match::new(Category::PrivateKey, &text[span]));
        }
    }
    let entropy_eligible = cfg.detect_high_entropy && field.is_some_and(is_entropy_eligible_field);

    // Split only at non-token characters; never discard an entire line
    // because a placeholder occurs elsewhere on it.
    for token in text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-')) {
        if token.len() < 16 {
            continue;
        }
        if cfg.detect_api_keys {
            let mut matched_specific_sk = false;
            for (prefix, min) in [
                ("sk-ant-", 40usize),
                ("sk-proj-", 40),
                ("sk-svcacct-", 40),
                ("sk-admin-", 40),
            ] {
                if let Some(tail) = token.strip_prefix(prefix) {
                    matched_specific_sk = true;
                    if tail.len() >= min && !is_placeholder(token) && entropy(tail) >= 3.0 {
                        return Some(Match::new(Category::ApiKey, token));
                    }
                    break;
                }
            }
            if !matched_specific_sk {
                if let Some(tail) = token.strip_prefix("sk-or-v1-") {
                    if tail.len() == 64
                        && tail.bytes().all(|b| b.is_ascii_hexdigit())
                        && entropy(tail) >= 3.0
                    {
                        return Some(Match::new(Category::ApiKey, token));
                    }
                } else if let Some(tail) = token.strip_prefix("sk-") {
                    // OpenAI `T3BlbkFJ` signature or legacy alphanumeric key (no hyphens/underscores,
                    // preventing kebab-case prose/code identifiers from matching).
                    let valid_legacy = (tail.contains("T3BlbkFJ") && tail.len() >= 40)
                        || (tail.len() >= 32 && tail.bytes().all(|b| b.is_ascii_alphanumeric()));
                    if valid_legacy && !is_placeholder(token) && entropy(tail) >= 3.0 {
                        return Some(Match::new(Category::ApiKey, token));
                    }
                } else if let Some(tail) = token.strip_prefix("AIza") {
                    if (35..=45).contains(&tail.len())
                        && !is_placeholder(token)
                        && entropy(tail) >= 3.5
                    {
                        return Some(Match::new(Category::ApiKey, token));
                    }
                }
            }
            // Gitleaks `aws-access-token`: 20-char uppercase/digit ID, entropy >= 3.0, not `*EXAMPLE`
            let aws_prefix = ["AKIA", "ASIA", "ABIA", "ACCA"]
                .iter()
                .any(|p| token.starts_with(p))
                || (token.starts_with("A3T")
                    && token
                        .as_bytes()
                        .get(3)
                        .is_some_and(|b| b.is_ascii_uppercase() || b.is_ascii_digit()));
            if aws_prefix
                && token.len() == 20
                && token
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && !token.ends_with("EXAMPLE")
                && entropy(token) >= 3.0
            {
                return Some(Match::new(Category::CloudCredential, token));
            }
        }
        if cfg.detect_tokens
            && (["ghp_", "gho_", "ghu_", "ghs_", "ghr_"].iter().any(|p| {
                token.strip_prefix(p).is_some_and(|tail| {
                    tail.len() >= 36
                        && tail.bytes().all(|b| b.is_ascii_alphanumeric())
                        && !is_placeholder(token)
                        && entropy(tail) >= 3.0
                })
            }) || token.strip_prefix("github_pat_").is_some_and(|tail| {
                tail.len() >= 40
                    && tail.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !is_placeholder(token)
                    && entropy(tail) >= 3.0
            }) || [
                ("glpat-", 20usize, 3.0f64),
                ("gldt-", 20, 3.0),
                ("glrt-", 20, 3.0),
                ("glsoat-", 20, 3.0),
                ("glft-", 20, 3.0),
                ("glffct-", 20, 3.0),
                ("glptt-", 40, 3.0),
                ("gloas-", 64, 3.0),
                ("xoxb-", 20, 2.5),
                ("xoxp-", 20, 2.5),
                ("xoxa-", 20, 2.5),
                ("xoxr-", 20, 2.5),
                ("xoxe-", 20, 2.5),
                ("xapp-", 20, 2.5),
            ]
            .iter()
            .any(|(prefix, min, min_ent)| {
                token.strip_prefix(prefix).is_some_and(|tail| {
                    tail.len() >= *min && !is_placeholder(token) && entropy(tail) >= *min_ent
                })
            }))
        {
            return Some(Match::new(Category::Token, token));
        }
        if entropy_eligible
            && (32..=256).contains(&token.len())
            && !is_placeholder(token)
            && !is_identifier_only(token)
            && entropy(token) >= 4.5
        {
            return Some(Match::new(Category::HighEntropy, token));
        }
    }

    // Cloud & Slack tokens containing `.`, `~`, `+`, `/` (Gitleaks `azure-ad-client-secret`,
    // `aws-amazon-bedrock-api-key-long-lived`, `slack-webhook-url`).
    if cfg.detect_api_keys && (text.contains("Q~") || text.contains("ABSK")) {
        for word in text.split(|c: char| {
            c.is_whitespace() || matches!(c, '\'' | '"' | '`' | ',' | ';' | '(' | ')' | '<' | '>')
        }) {
            if let Some(tail) = word.strip_prefix("ABSK") {
                let core = tail.trim_end_matches('=');
                if (109..=269).contains(&core.len())
                    && tail.len() - core.len() <= 2
                    && core
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
                    && entropy(core) >= 3.0
                {
                    return Some(Match::new(Category::CloudCredential, word));
                }
            }
            if (37..=40).contains(&word.len())
                && word.as_bytes().get(4..6) == Some(b"Q~")
                && word.as_bytes()[3].is_ascii_digit()
                && word.as_bytes()[..3]
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'~' | b'.'))
                && word.as_bytes()[6..]
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'~' | b'.' | b'-'))
                && entropy(word) >= 3.0
            {
                return Some(Match::new(Category::CloudCredential, word));
            }
        }
    }
    if cfg.detect_tokens && text.contains("hooks.slack.com/") {
        for (i, matched) in text.match_indices("hooks.slack.com/") {
            let path = &text[i + matched.len()..];
            for prefix in ["services/", "workflows/", "triggers/"] {
                if let Some(secret) = path.strip_prefix(prefix) {
                    let token = secret
                        .split(|c: char| {
                            c.is_whitespace()
                                || matches!(c, '\'' | '"' | '`' | ',' | ';' | ')' | '>')
                        })
                        .next()
                        .unwrap_or("");
                    if (43..=56).contains(&token.len())
                        && token
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
                        && entropy(token) >= 3.0
                    {
                        return Some(Match::new(Category::Token, token));
                    }
                }
            }
        }
    }

    // Assignment context handles pasted configuration and environment variables.
    for (i, sep_str) in text.match_indices(['=', ':']) {
        let sep = sep_str.as_bytes()[0] as char;
        let prev_byte = if i > 0 {
            Some(text.as_bytes()[i - 1])
        } else {
            None
        };
        let next_byte = text.as_bytes().get(i + 1).copied();
        // Skip comparison, arrow, scope, and walrus prefixes (`==`, `!=`, `<=`, `>=`, `=>`, `::`, `:=`)
        if sep == '='
            && (matches!(prev_byte, Some(b'=' | b'!' | b'<' | b'>'))
                || matches!(next_byte, Some(b'=' | b'>')))
        {
            continue;
        }
        if sep == ':' && (prev_byte == Some(b':') || matches!(next_byte, Some(b':' | b'='))) {
            continue;
        }
        // Fixed-size lookbehind/lookahead keeps each separator O(1),
        // even for adversarial repeated assignments without whitespace.
        let mut start = i.saturating_sub(256);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        let lookbehind = &text[start..i];
        let line_slice = lookbehind.rsplit('\n').next().unwrap_or(lookbehind);
        let prefix = line_slice.trim_end().trim_end_matches(['\'', '"', '`']);
        let key_start = prefix
            .char_indices()
            .rfind(|&(_, c)| !c.is_ascii_alphanumeric() && c != '_')
            .map_or(0, |(p, c)| {
                // The separator may be a multi-byte UTF-8 char (e.g. `±`):
                // advance by its full encoded length, never `+ 1`, or the
                // slices below panic on a non-char-boundary.
                p + c.len_utf8()
            });
        let key = &prefix[key_start..];
        let line_before_key = prefix[..key_start].trim_end_matches(['\'', '"', '`']);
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
            let window = rest[..end].trim_start();
            let quote = window
                .chars()
                .next()
                .filter(|c| matches!(c, '\'' | '"' | '`'));
            let complete = if let Some(q) = quote {
                window[1..].contains(q)
            } else {
                window
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, ';' | ',' | '#'))
            };
            if rest.len() > end && !complete {
                return Some(Match::new(category, window));
            }
            let value = assignment_value(&rest[..end]);
            let valid = match category {
                Category::Password => is_valid_password_assignment_value(
                    value,
                    key,
                    sep,
                    quote.is_some(),
                    line_before_key,
                ),
                Category::CloudCredential => is_valid_cloud_secret_value(key, value),
                _ => false,
            };
            if valid {
                return Some(Match::new(category, value));
            }
        }
    }

    if cfg.detect_tokens {
        let field_is_auth = field.is_some_and(|k| {
            k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("proxy-authorization")
        });
        let mut words = text
            .split(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ':' | '\'' | '"' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
                    )
            })
            .filter(|s| !s.is_empty())
            .peekable();
        let mut previous = "";
        while let Some(word) = words.next() {
            let is_bearer = word.eq_ignore_ascii_case("bearer");
            let is_basic = word.eq_ignore_ascii_case("basic");
            if is_bearer || is_basic {
                if let Some(&raw_value) = words.peek() {
                    let value = raw_value.trim_end_matches(['.', '?', '!']);
                    let context = field_is_auth
                        || previous.eq_ignore_ascii_case("authorization")
                        || previous.eq_ignore_ascii_case("proxy-authorization");
                    if is_basic {
                        // `Basic` requires explicit Authorization header/field context and
                        // must decode as standard Base64 `user:password` whose password is
                        // not a placeholder — eliminating prose ("basic routing.") and words.
                        if context && is_valid_basic_credentials(value) {
                            return Some(Match::new(Category::Authorization, value));
                        }
                    } else if is_valid_bearer_token(value, context) {
                        return Some(Match::new(Category::Authorization, value));
                    }
                }
            }
            previous = word;
        }
        // Gitleaks `curl-auth-user`: `curl ... (-u|--user) user:password`
        if text.contains("curl") && (text.contains("-u") || text.contains("--user")) {
            if let Some(cred) = curl_user_secret(text) {
                return Some(Match::new(Category::Authorization, cred));
            }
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
                    .split(['/', '?', '#', ' ', '\n', '\r', '\t', '\'', '"', '`'])
                    .next()
                    .unwrap_or("");
                if let Some((info, _)) = authority.rsplit_once('@') {
                    if info
                        .split_once(':')
                        .is_some_and(|(_, password)| populated(password))
                    {
                        return Some(Match::new(Category::ConnectionString, info));
                    }
                }
            }
        }
    }
    None
}

fn is_valid_bearer_token(value: &str, auth_context: bool) -> bool {
    if value.is_empty() || is_placeholder(value) || is_identifier_only(value) {
        return false;
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
    {
        return false;
    }
    // JWT (`eyJ<header>.eyJ<payload>.<sig>`)
    if is_jwt(value) {
        return entropy(value) >= 3.0;
    }
    if is_uuid_or_version(value) {
        return false;
    }
    if auth_context {
        value.len() >= 12 && entropy(value) >= 3.0
    } else {
        value.len() >= 16 && entropy(value) >= 3.3
    }
}

fn is_jwt(value: &str) -> bool {
    let mut parts = value.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    h.starts_with("eyJ") && h.len() >= 10 && p.starts_with("eyJ") && p.len() >= 10 && s.len() >= 8
}

fn is_uuid_or_version(value: &str) -> bool {
    // UUID `8-4-4-4-12` hex
    if value.len() == 36 {
        let b = value.as_bytes();
        if b[8] == b'-'
            && b[13] == b'-'
            && b[18] == b'-'
            && b[23] == b'-'
            && b.iter()
                .enumerate()
                .all(|(i, &c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
        {
            return true;
        }
    }
    // Semver / version tags (`v1.2.3-rc.1`, `2026-12-16T14:00:00Z`)
    let v = value.strip_prefix(['v', 'V']).unwrap_or(value);
    v.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && v.contains(['.', '-'])
        && v.bytes().filter(|b| b.is_ascii_alphabetic()).count() <= 4
}

fn is_valid_basic_credentials(value: &str) -> bool {
    if value.len() < 4 || value.len() > 512 || !value.len().is_multiple_of(4) {
        return false;
    }
    let Some(decoded) = decode_base64(value) else {
        return false;
    };
    let Ok(creds) = std::str::from_utf8(&decoded) else {
        return false;
    };
    let Some((user, pass)) = creds.split_once(':') else {
        return false;
    };
    if user.is_empty() || pass.is_empty() || creds.bytes().any(|b| b.is_ascii_control()) {
        return false;
    }
    // Allow synthetic `"user:password"` (`dXNlcjpwYXNzd29yZA==`) in corpus while
    // rejecting redacted/variable/apikey placeholders inside decoded Basic creds.
    !matches!(
        pass.to_ascii_lowercase().as_str(),
        "<redacted>" | "[redacted]" | "***" | "..." | "apikey" | "api_key" | "api-key"
    ) && !is_variable_or_template_ref(pass)
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (idx, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                if idx < 2 || (idx == 2 && chunk[3] != b'=') {
                    return None;
                }
                pad += 1;
                vals[idx] = 0;
            } else {
                if pad > 0 {
                    return None;
                }
                vals[idx] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return None,
                };
            }
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if pad < 2 {
            out.push((vals[1] << 4) | (vals[2] >> 2));
        }
        if pad < 1 {
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    Some(out)
}

fn curl_user_secret(text: &str) -> Option<&str> {
    let mut tokens = text.split_whitespace().peekable();
    let mut saw_curl = false;
    while let Some(tok) = tokens.next() {
        let clean = tok.trim_matches(['\'', '"', '`']);
        if clean == "curl" {
            saw_curl = true;
            continue;
        }
        if !saw_curl {
            continue;
        }
        let cred_arg = if matches!(clean, "-u" | "--user") {
            tokens.peek().copied()
        } else {
            clean
                .strip_prefix("-u=")
                .or_else(|| clean.strip_prefix("--user="))
        };
        if let Some(raw_cred) = cred_arg {
            let cred = raw_cred.trim_matches(['\'', '"', '`', ';', ',']);
            if let Some((user, pass)) = cred.split_once(':') {
                if !user.is_empty()
                    && !is_variable_or_template_ref(user)
                    && pass.len() >= 6
                    && populated(pass)
                {
                    return Some(cred);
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
    if let Some(quote) = rest
        .chars()
        .next()
        .filter(|c| matches!(c, '\'' | '"' | '`'))
    {
        let rest = &rest[1..];
        return rest.split(quote).next().unwrap_or("");
    }
    rest.split(|c: char| c.is_whitespace() || matches!(c, ';' | ',' | '#'))
        .next()
        .unwrap_or("")
}

fn entropy(text: &str) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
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

    const SAMPLE_ALPHABET: &str =
        "9f2c8a41d7e3b56K01cF4B9D2E8A7C3F6b1d4e9R0a8c2M5d7e1f4W9c0b3d6X8Z";

    fn sample_tail(len: usize) -> String {
        SAMPLE_ALPHABET.chars().cycle().take(len).collect()
    }

    fn sample_pem(kind: &str) -> String {
        format!(
            "-----BEGIN {kind}-----\nMIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC7VJTUt9Us8cKj\nMzEfYyjiWA4R4/M2bS1+fWIcPm15A7h2b7rW9xK3qP0vL8nJ5dF4gH6jK2mN9pQ1\n-----END {kind}-----"
        )
    }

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
            ("Authorization: Bearer tok123456789abc", None),
        ] {
            assert_eq!(
                detect(text, field, &cfg).map(|m| m.category),
                Some(Category::Authorization)
            );
        }
        assert_eq!(detect("Basic dTpw", None, &cfg), None);
        // Short / word / placeholder bearer values never trigger
        for clean in [
            "Authorization: Bearer x",
            "Authorization: Bearer apikey",
            "Authorization: Bearer YOUR_API_KEY",
            "Authorization: Basic apikey",
        ] {
            assert_eq!(detect(clean, None, &cfg), None, "{clean}");
        }
    }

    #[test]
    fn review_regressions_and_apikey_keyword_immunity() {
        let cfg = SecurityConfig::default();
        for text in [
            "Explain basic authentication",
            "It is basic routing.",
            "basic api-keys and basic blue/green deploys",
            "Bearer authentication.",
            "Bearer apikey",
            "Bearer my_apikey",
            "password='<REDACTED>' # comment",
            "password = apikey",
            "accountkey = apikey",
            "pub fn validate_password(password: &str) -> Result<(), String>",
            "interface Login { password: string; apiKey: string; }",
            "if password == input_password { return Ok(()); }",
            "password::verify(hash, pwd)",
            "User { username, password: req.password }",
            "-----BEGIN PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIE...\n-----END RSA PRIVATE KEY-----",
            "sk-learn-classification-pipeline-configuration",
        ] {
            assert_eq!(detect(text, None, &cfg), None, "{text}");
        }
        for (field, val) in [
            ("apiKey", "apikey"),
            ("apiKey", "local"),
            ("auth_mode", "apikey"),
            ("password", "apikey"),
            ("password", "string"),
            ("require_password", "false"),
            ("has_password", "true"),
            ("accountkey", "apikey"),
        ] {
            assert_eq!(detect(val, Some(field), &cfg), None, "{field}={val}");
        }
        for text in [
            "-H 'Authorization: Bearer tok123456789abc'",
            "Authorization:Bearer tok123456789abc",
        ] {
            assert_eq!(
                detect(text, None, &cfg).map(|m| m.category),
                Some(Category::Authorization),
                "{text}"
            );
        }
        assert_eq!(
            detect("Bearer tok123456789abc", Some("authorization"), &cfg).map(|m| m.category),
            Some(Category::Authorization)
        );
        for text in [
            "Use DB_PASSWORD=synthetic",
            "password: abc=def",
            "POSTGRES_PASSWORD=synthetic",
            "password='<REDACTED>' password=synthetic",
            "password=changeme",
        ] {
            assert_eq!(
                detect(text, None, &cfg).map(|m| m.category),
                Some(Category::Password),
                "{text}"
            );
        }
    }

    #[test]
    fn prefix_thresholds_entropy_and_flags() {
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
                let text = format!("{prefix}{}", sample_tail(len));
                assert_eq!(
                    detect(&text, None, &cfg).map(|m| m.category),
                    (len == min).then_some(category),
                    "{prefix}/{len}"
                );
            }
            // Gitleaks repeated-char dummy padding (`aaaa...`) must not match
            let dummy = format!("{prefix}{}", "a".repeat(min));
            assert_eq!(detect(&dummy, None, &cfg), None, "dummy {prefix}");

            cfg.detect_api_keys = false;
            cfg.detect_tokens = false;
            assert_eq!(
                detect(&format!("{prefix}{}", sample_tail(min)), None, &cfg),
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
            "password=synthetic".to_string(),
            sample_pem("PRIVATE KEY"),
            "postgres://u:p@db".to_string(),
            "Authorization: Bearer tok123456789abc".to_string(),
            "AKIA0123456789ABCDEF".to_string(),
        ] {
            assert_eq!(detect(&text, None, &cfg), None);
        }
    }

    #[test]
    fn synthetic_categories() {
        let cfg = SecurityConfig::default();
        for (text, category) in [
            (format!("sk-proj-{}", sample_tail(48)), Category::ApiKey),
            ("AKIA0123456789ABCDEF".into(), Category::CloudCredential),
            (format!("ghp_{}", sample_tail(36)), Category::Token),
            (sample_pem("OPENSSH PRIVATE KEY"), Category::PrivateKey),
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
            assert_eq!(
                detect(&text, None, &cfg).map(|m| m.category),
                Some(category),
                "{text}"
            );
        }
        // AWS `*EXAMPLE` doc keys are allowlisted per Gitleaks `aws-access-token`
        assert_eq!(detect("AKIAIOSFODNN7EXAMPLE", None, &cfg), None);
        // Runtime-assembled partner formats (avoids literal push-protection strings in git blobs)
        let openrouter = format!("{}{}", "sk-or-v1-", "0123456789abcdef".repeat(4));
        assert_eq!(
            detect(&openrouter, None, &cfg).map(|m| m.category),
            Some(Category::ApiKey)
        );
        let slack_hook = format!(
            "https://{}/services/{}/{}/{}",
            "hooks.slack.com", "T0123456789", "B0123456789", "9f2c8a41d7e3b56K01cF4B9D"
        );
        assert_eq!(
            detect(&slack_hook, None, &cfg).map(|m| m.category),
            Some(Category::Token)
        );
    }

    #[test]
    fn matched_secret_is_the_credential_not_the_surrounding_text() {
        // Redaction replaces exactly what matched, so the surrounding
        // prompt must survive verbatim.
        let cfg = SecurityConfig::default();
        let key = format!("sk-proj-{}", sample_tail(48));
        let m = detect(&format!("api key: {key} please rotate"), None, &cfg).unwrap();
        assert_eq!(m.category, Category::ApiKey);
        assert_eq!(m.secret, key);
        let m = detect(
            "run curl -u admin:synthetic-password https://db",
            None,
            &cfg,
        )
        .unwrap();
        assert_eq!(m.category, Category::Authorization);
        assert_eq!(m.secret, "admin:synthetic-password");
        let m = detect("postgres://user:synthetic-password@db/test", None, &cfg).unwrap();
        assert_eq!(m.category, Category::ConnectionString);
        assert_eq!(m.secret, "user:synthetic-password");
        let pem = sample_pem("PRIVATE KEY");
        let text = format!("here is my key:\n{pem}\nthanks");
        let m = detect(&text, None, &cfg).unwrap();
        assert_eq!(m.category, Category::PrivateKey);
        assert_eq!(m.secret, pem);
        // password field values are wholly secret
        let m = detect("synthetic-password", Some("password"), &cfg).unwrap();
        assert_eq!(m.secret, "synthetic-password");
    }

    #[test]
    fn placeholders_and_questions() {
        let cfg = SecurityConfig::default();
        for text in [
            "How do I reset my password?",
            "Bearer ${API_TOKEN}",
            "Bearer $API_TOKEN",
            "password=<REDACTED>",
            "password=${PASSWORD}",
            "password=$PASSWORD",
            "postgres://app:$DB_PASSWORD@localhost/db",
            "postgres://app:apikey@localhost/db",
        ] {
            assert_eq!(detect(text, None, &cfg), None, "{text}");
        }
        let text = format!("<REDACTED> sk-proj-{}", sample_tail(48));
        assert_eq!(
            detect(&text, None, &cfg).map(|m| m.category),
            Some(Category::ApiKey)
        );
        assert_eq!(detect("<REDACTED>", Some("password"), &cfg), None);
        assert_eq!(
            detect("synthetic", Some("password"), &cfg).map(|m| m.category),
            Some(Category::Password)
        );
    }

    #[test]
    fn switches_and_contextual_entropy() {
        let mut cfg = SecurityConfig::default();
        let key = format!("sk-proj-{}", sample_tail(48));
        cfg.detect_api_keys = false;
        assert_eq!(detect(&key, None, &cfg), None);
        let value = "Zj4kQ9pR2wX7nM8vB3cL5tY1uH6gJ0sD1aE9xK2mP7qW4rT6yN3bV8cX5zL1jH4f";
        assert_eq!(detect(value, Some("secret"), &cfg), None);
        cfg.detect_high_entropy = true;
        assert_eq!(
            detect(value, Some("secret"), &cfg).map(|m| m.category),
            Some(Category::HighEntropy)
        );
        assert_eq!(
            detect(value, Some("apiKey"), &cfg).map(|m| m.category),
            Some(Category::HighEntropy)
        );
        // Base64 alphabet tables (`a..z` sequential stopword) and metadata fields stay clean
        let b64_alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        assert_eq!(detect(b64_alphabet, Some("secret"), &cfg), None);
        assert_eq!(detect(value, Some("next_page_token"), &cfg), None);
        assert_eq!(detect(value, Some("max_tokens"), &cfg), None);
        assert_eq!(detect("apikey", Some("apiKey"), &cfg), None);
        assert_eq!(detect(value, None, &cfg), None);
        cfg.enabled = false;
        assert_eq!(detect("password=synthetic", None, &cfg), None);
    }

    #[test]
    fn multibyte_utf8_near_assignments_and_boundaries_never_panics() {
        let cfg = SecurityConfig::default();
        // Production regression: multi-byte non-identifier chars (`±`, `—`,
        // `…`, CJK, emoji) as the last separator before `=` / `:`, plus
        // straddling the 256-byte lookbehind and 4096-byte lookahead windows.
        for clean in [
            "latency 25 ± 3 µs/KB: within budget".to_string(),
            "tolerance ±= 5".to_string(),
            "delta ± : 0.01".to_string(),
            "x — = y".to_string(),
            "日本語=テスト".to_string(),
            "🔑: placeholder".to_string(),
            "# ± \"password\" = \"the secret\"".to_string(),
            "-----BEGIN ±-----".to_string(),
            "🔑🔑Q~not-an-azure-secret-with-utf8-prefix".to_string(),
            "https://hooks.slack.com/services/±/—/🔑".to_string(),
            "postgres://u:apikey@db/±".to_string(),
            format!("{}± = value", "±".repeat(200)),
            format!("{}🔑: value", "🔑".repeat(100)),
        ] {
            assert_eq!(detect(&clean, None, &cfg), None, "{clean}");
        }

        // Credentials adjacent to multi-byte UTF-8 still match cleanly and
        // extract only the credential value.
        for (text, expected_cat, expected_secret) in [
            (
                "±password=synthetic-pass".to_string(),
                Category::Password,
                "synthetic-pass",
            ),
            (
                "メモ—DB_PASSWORD=\"synthetic±pass\" # note".to_string(),
                Category::Password,
                "synthetic±pass",
            ),
            (
                format!("{}±password=synthetic-pass", "—".repeat(120)),
                Category::Password,
                "synthetic-pass",
            ),
            (
                format!("password=synthetic{}", "±".repeat(2500)),
                Category::Password,
                "", // truncated >4096-byte unclosed value conservatively matches
            ),
        ] {
            let matched = detect(&text, None, &cfg).expect(&text);
            assert_eq!(matched.category, expected_cat, "{text}");
            if !expected_secret.is_empty() {
                assert_eq!(matched.secret, expected_secret, "{text}");
            }
        }
    }
}
