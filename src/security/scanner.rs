//! Bounded inspection of original JSON. Verdict locations are built
//! from recognized schema field names only; `matched_text` carries the
//! exact detected credential for gated (`--debug`) diagnostics and for
//! the redaction strategy — it must never reach logs, metrics or client
//! errors ungated.
use super::patterns::{self, Category, Match};
use crate::config::SecurityConfig;
use serde_json::Value;

/// Why an inspection could not finish. Carried on the verdict so the
/// rejection log can name the exact bound that tripped — previously
/// `inspection_incomplete` gave no clue whether it was bytes, nodes,
/// depth, an oversized embedded JSON candidate, or malformed data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompleteCause {
    /// Total inspected text bytes exceeded `Limits::bytes`.
    Bytes,
    /// JSON nodes walked exceeded `Limits::nodes`.
    Nodes,
    /// Nesting depth exceeded `Limits::depth`.
    Depth,
    /// A bracket-leading embedded JSON candidate exceeded
    /// `Limits::embedded_bytes` before parsing.
    EmbeddedBytes,
    /// Malformed / duplicate-member / recursion-limited JSON in an
    /// embedded candidate (`arguments`/`input`); never skipped.
    MalformedEmbeddedJson,
    /// The blocking scan exceeded the worker deadline.
    Deadline,
    /// The blocking scan worker panicked or aborted before producing a verdict.
    WorkerFailed,
}

impl IncompleteCause {
    /// Fixed log/metric-safe cause label (never payload-derived).
    pub const fn as_str(self) -> &'static str {
        match self {
            IncompleteCause::Bytes => "scan_bytes_limit",
            IncompleteCause::Nodes => "scan_nodes_limit",
            IncompleteCause::Depth => "scan_depth_limit",
            IncompleteCause::EmbeddedBytes => "embedded_json_bytes_limit",
            IncompleteCause::MalformedEmbeddedJson => "malformed_embedded_json",
            IncompleteCause::Deadline => "scan_deadline",
            IncompleteCause::WorkerFailed => "scan_worker_failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    Detected {
        category: Category,
        location: String,
        matched_text: String,
    },
    Incomplete {
        cause: IncompleteCause,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub bytes: usize,
    pub nodes: usize,
    pub depth: usize,
    pub embedded_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        // Raising these is cheap: measured scan cost is ~25 µs/KB release
        // (docs/secret-detection-evaluation.md §Performance), and the 2 s
        // worker deadline still bounds caller-visible latency. The old
        // defaults (100k nodes / 64 KiB embedded) only covered ~5–6 MB of
        // typical chat payloads and rejected large coding-agent contexts
        // that are otherwise perfectly ordinary traffic.
        Self {
            bytes: 64 * 1024 * 1024,
            nodes: 1_000_000,
            depth: 128,
            embedded_bytes: 1024 * 1024,
        }
    }
}

impl Limits {
    /// Effective limits for a request from the runtime security config.
    pub fn from_config(cfg: &SecurityConfig) -> Self {
        Self {
            bytes: cfg.max_scan_bytes,
            nodes: cfg.max_scan_nodes,
            depth: cfg.max_scan_depth,
            embedded_bytes: cfg.max_embedded_json_bytes,
        }
    }
}

/// Synchronous bounded work; async integration must run this off the executor
/// with bounded concurrency. Incomplete is never interchangeable with Clean.
pub fn scan(value: &Value, cfg: &SecurityConfig, limits: Limits) -> Verdict {
    if !cfg.enabled {
        return Verdict::Clean;
    }
    let mut state = State {
        cfg,
        remaining: limits,
        max_depth: limits.depth,
    };
    state.walk(value, "", None, 0).unwrap_or(Verdict::Clean)
}

/// Placeholder substituted for every detected credential under the
/// `redact` strategy. Bracketed and non-credential-shaped, so it can
/// never re-trigger a detector.
pub const REDACTED: &str = "[REDACTED]";

/// Redaction pass (`strategy = "redact"`): walk the ENTIRE payload,
/// replacing every detected credential with [`REDACTED`] instead of
/// stopping at the first hit. Mirrors `scan`'s bounds and embedded-JSON
/// rules (fail closed on exhaustion, parse serialized tool arguments);
/// embedded JSON is re-serialized in place when its decoded content was
/// redacted. Returns `Detected` (first match — metrics and gated
/// diagnostics only, the payload is already sanitized), `Clean` when
/// nothing matched, or `Incomplete` when the inspection budget ran out:
/// a partially redacted payload is never forwarded, callers fail closed
/// exactly like `scan`.
pub fn redact(value: &mut Value, cfg: &SecurityConfig, limits: Limits) -> Verdict {
    if !cfg.enabled {
        return Verdict::Clean;
    }
    let mut redactor = Redactor {
        cfg,
        remaining: limits,
        max_depth: limits.depth,
        incomplete: None,
        first: None,
    };
    redactor.walk(value, "", None, 0);
    if let Some(cause) = redactor.incomplete {
        return Verdict::Incomplete { cause };
    }
    redactor
        .first
        .map_or(Verdict::Clean, |(category, location, matched_text)| {
            Verdict::Detected {
                category,
                location,
                matched_text,
            }
        })
}

struct State<'a> {
    cfg: &'a SecurityConfig,
    remaining: Limits,
    max_depth: usize,
}
impl State<'_> {
    fn charge(&mut self, bytes: usize) -> bool {
        match self.remaining.bytes.checked_sub(bytes) {
            Some(n) => {
                self.remaining.bytes = n;
                true
            }
            None => false,
        }
    }
    fn text(
        &mut self,
        text: &str,
        path: &str,
        field: Option<&str>,
        depth: usize,
    ) -> Option<Verdict> {
        if !self.charge(text.len()) {
            return Some(Verdict::Incomplete {
                cause: IncompleteCause::Bytes,
            });
        }
        let trimmed = text.trim();
        let expected = matches!(field, Some("arguments" | "input"));
        let candidate = trimmed.starts_with('{') || trimmed.starts_with('[');
        let embedded = if candidate {
            if text.len() > self.remaining.embedded_bytes {
                return Some(Verdict::Incomplete {
                    cause: IncompleteCause::EmbeddedBytes,
                });
            } else {
                match serde_json::from_str::<PreservedValue>(trimmed) {
                    Ok(value) => Some(value.0),
                    Err(error)
                        if expected
                            || error.to_string().contains("recursion limit")
                            || error.to_string().contains("duplicate member") =>
                    {
                        return Some(Verdict::Incomplete {
                            cause: IncompleteCause::MalformedEmbeddedJson,
                        })
                    }
                    Err(_) => None,
                }
            }
        } else {
            None
        };
        // Valid serialized data gets structural password/cloud handling.
        // Scan the raw representation for format-based credentials too.
        if embedded.is_some() && field.is_some() && !matches!(trimmed, "{}" | "[]") {
            // Preserve outer-field value checks (e.g. bracketed password strings
            // like `"[12345]"`) while still validating the actual value shape.
            if let Some(matched) = patterns::detect(trimmed, field, self.cfg) {
                return Some(Verdict::Detected {
                    category: matched.category,
                    location: path.into(),
                    matched_text: matched.secret,
                });
            }
        }
        let mut raw_cfg = self.cfg.clone();
        if embedded.is_some() {
            raw_cfg.detect_passwords = false;
            // Embedded keys/values receive cloud assignment context below.
            // Keep format-based API-key scanning in the decoded traversal.
            raw_cfg.detect_api_keys = false;
        }
        if let Some(matched) = patterns::detect(text, field, &raw_cfg) {
            return Some(Verdict::Detected {
                category: matched.category,
                location: path.into(),
                matched_text: matched.secret,
            });
        }
        // Tool arguments can contain serialized JSON. Parsing is bounded by
        // the byte budget and serde_json's built-in recursion limit. Malformed
        // JSON-looking strings fail closed rather than silently skipping content.
        if let Some(inner) = embedded {
            return self.walk(&inner, path, None, depth + 1);
        }
        None
    }
    fn walk(
        &mut self,
        value: &Value,
        path: &str,
        field: Option<&str>,
        depth: usize,
    ) -> Option<Verdict> {
        if depth > self.max_depth {
            return Some(Verdict::Incomplete {
                cause: IncompleteCause::Depth,
            });
        }
        if self.remaining.nodes == 0 {
            return Some(Verdict::Incomplete {
                cause: IncompleteCause::Nodes,
            });
        }
        self.remaining.nodes -= 1;
        // Charge field context every time it is normalized by detection,
        // including repeated array elements under a long arbitrary key.
        if !self.charge(field.map_or(0, str::len)) {
            return Some(Verdict::Incomplete {
                cause: IncompleteCause::Bytes,
            });
        }
        match value {
            Value::String(text) => self.text(text, path, field, depth),
            Value::Object(object) => {
                for (key, value) in object {
                    let segment = safe_field(key);
                    let next = if path.is_empty() {
                        segment.into()
                    } else {
                        format!("{path}.{segment}")
                    };
                    // Keys are content too; raw keys never enter the result.
                    if let Some(verdict) = self.text(key, &next, None, depth) {
                        return Some(verdict);
                    }
                    if let Some(verdict) = self.walk(value, &next, Some(key), depth + 1) {
                        return Some(verdict);
                    }
                }
                None
            }
            Value::Array(array) => {
                for (i, value) in array.iter().enumerate() {
                    if let Some(verdict) =
                        self.walk(value, &format!("{path}[{i}]"), field, depth + 1)
                    {
                        return Some(verdict);
                    }
                }
                None
            }
            // Numeric populated password fields are also secrets; booleans are never credentials.
            Value::Number(_) => self.text(&value.to_string(), path, field, depth),
            Value::Bool(_) | Value::Null => None,
        }
    }
}

// Reject duplicate members as incomplete so overwritten credentials cannot
// disappear and no synthetic nesting is created. Parsing has a size cap.
struct PreservedValue(Value);
impl<'de> serde::Deserialize<'de> for PreservedValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PreservedValue;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(PreservedValue(v.into()))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(PreservedValue(v.into()))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(PreservedValue(v.into()))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(PreservedValue(Value::from(v)))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(PreservedValue(v.into()))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(PreservedValue(Value::Null))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(PreservedValue(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(PreservedValue(Value::Array(values)))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut object = serde_json::Map::new();
                while let Some((key, PreservedValue(value))) =
                    map.next_entry::<String, PreservedValue>()?
                {
                    if object.contains_key(&key) {
                        return Err(serde::de::Error::custom("duplicate member"));
                    }
                    object.insert(key, value);
                }
                Ok(PreservedValue(Value::Object(object)))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

fn safe_field(key: &str) -> &'static str {
    match key {
        "messages" => "messages",
        "content" => "content",
        "role" => "role",
        "system" => "system",
        "tools" => "tools",
        "tool_calls" => "tool_calls",
        "function" => "function",
        "arguments" => "arguments",
        "input" => "input",
        "text" => "text",
        "metadata" => "metadata",
        "model" => "model",
        _ => "<unknown>",
    }
}

/// Mutating counterpart of [`State`] for the `redact` strategy: keeps
/// walking after a match and replaces the credential in place, so one
/// pass sanitizes every occurrence instead of stopping at the first.
struct Redactor<'a> {
    cfg: &'a SecurityConfig,
    remaining: Limits,
    max_depth: usize,
    incomplete: Option<IncompleteCause>,
    first: Option<(Category, String, String)>,
}

impl Redactor<'_> {
    fn charge(&mut self, bytes: usize) -> bool {
        match self.remaining.bytes.checked_sub(bytes) {
            Some(n) => {
                self.remaining.bytes = n;
                true
            }
            None => false,
        }
    }

    fn over_budget(&mut self, cause: IncompleteCause) -> bool {
        // first cause wins; later exhaustion is still failure but the
        // diagnostic should name the bound that tripped first
        self.incomplete.get_or_insert(cause);
        false
    }

    /// First match wins the verdict; later matches only redact.
    fn record(&mut self, category: Category, location: &str, secret: &str) {
        if self.first.is_none() {
            self.first = Some((category, location.into(), secret.into()));
        }
    }

    /// Redact every credential inside one text value; true when modified.
    fn text(&mut self, text: &mut String, path: &str, field: Option<&str>, depth: usize) -> bool {
        if !self.charge(text.len()) {
            return self.over_budget(IncompleteCause::Bytes);
        }
        let trimmed = text.trim();
        let expected = matches!(field, Some("arguments" | "input"));
        let candidate = trimmed.starts_with('{') || trimmed.starts_with('[');
        let embedded = if candidate {
            if text.len() > self.remaining.embedded_bytes {
                return self.over_budget(IncompleteCause::EmbeddedBytes);
            } else {
                match serde_json::from_str::<PreservedValue>(trimmed) {
                    Ok(value) => Some(value.0),
                    Err(error)
                        if expected
                            || error.to_string().contains("recursion limit")
                            || error.to_string().contains("duplicate member") =>
                    {
                        return self.over_budget(IncompleteCause::MalformedEmbeddedJson);
                    }
                    Err(_) => None,
                }
            }
        } else {
            None
        };
        // Field-value rules on the whole bracketed value: a secret-named
        // field (password/cloud) whose value is serialized JSON is wholly
        // the credential, so the placeholder replaces it entirely. Other
        // fields (e.g. tool `arguments`) keep their structure: secrets
        // inside the serialized text are patched by the decoded walk
        // below, not by nuking the whole value.
        if embedded.is_some() && field.is_some() && !matches!(trimmed, "{}" | "[]") {
            if let Some(Match { category, secret }) =
                field.and_then(|field| patterns::field_value_match(trimmed, field, self.cfg))
            {
                self.record(category, path, &secret);
                *text = REDACTED.into();
                return true;
            }
        }
        let mut raw_cfg = self.cfg.clone();
        if embedded.is_some() {
            raw_cfg.detect_passwords = false;
            raw_cfg.detect_api_keys = false;
        }
        let mut modified = false;
        // A single value can carry several distinct credentials; keep
        // scanning until nothing matches. Each replacement removes every
        // occurrence of one secret, so the loop always makes progress.
        while let Some(Match { category, secret }) = patterns::detect(text, field, &raw_cfg) {
            self.record(category, path, &secret);
            *text = text.replace(&secret, REDACTED);
            modified = true;
        }
        // Embedded tool arguments: redact the decoded structure, then
        // re-serialize. The decoded walk runs the full rule set, so it
        // covers format-based credentials the raw pass above found
        // inside the serialized text as well.
        if let Some(mut inner) = embedded {
            if self.walk(&mut inner, path, None, depth + 1) {
                if let Ok(serialized) = serde_json::to_string(&inner) {
                    *text = serialized;
                    modified = true;
                }
            }
        }
        modified
    }

    fn walk(&mut self, value: &mut Value, path: &str, field: Option<&str>, depth: usize) -> bool {
        if depth > self.max_depth {
            return self.over_budget(IncompleteCause::Depth);
        }
        if self.remaining.nodes == 0 {
            return self.over_budget(IncompleteCause::Nodes);
        }
        self.remaining.nodes -= 1;
        // Charge field context every time it is normalized by detection,
        // including repeated array elements under a long arbitrary key.
        if !self.charge(field.map_or(0, str::len)) {
            return self.over_budget(IncompleteCause::Bytes);
        }
        match value {
            Value::String(text) => self.text(text, path, field, depth),
            Value::Object(map) => {
                let mut modified = false;
                let mut rebuilt = serde_json::Map::new();
                for (mut key, mut val) in std::mem::take(map) {
                    let segment = safe_field(&key);
                    let next = if path.is_empty() {
                        segment.into()
                    } else {
                        format!("{path}.{segment}")
                    };
                    // Keys are content: a credential inside a key is
                    // redacted too (keys never carry embedded JSON).
                    // Distinct secret keys can collide after redaction;
                    // suffix to keep both members.
                    if !self.charge(key.len()) {
                        return self.over_budget(IncompleteCause::Bytes);
                    }
                    if let Some(Match { category, secret }) = patterns::detect(&key, None, self.cfg)
                    {
                        self.record(category, &next, &secret);
                        key = key.replace(&secret, REDACTED);
                        modified = true;
                    }
                    if self.walk(&mut val, &next, Some(key.as_str()), depth + 1) {
                        modified = true;
                    }
                    let mut owned = key.clone();
                    let mut n = 1;
                    while rebuilt.contains_key(&owned) {
                        owned = format!("{key}[{n}]");
                        n += 1;
                    }
                    rebuilt.insert(owned, val);
                }
                *map = rebuilt;
                modified
            }
            Value::Array(array) => {
                let mut modified = false;
                for (i, val) in array.iter_mut().enumerate() {
                    if self.walk(val, &format!("{path}[{i}]"), field, depth + 1) {
                        modified = true;
                    }
                }
                modified
            }
            // Numeric populated password fields are also secrets; the
            // number becomes the placeholder string.
            Value::Number(_) => {
                let mut text = value.to_string();
                let modified = self.text(&mut text, path, field, depth);
                if modified {
                    *value = Value::String(text);
                }
                modified
            }
            Value::Bool(_) | Value::Null => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn inspect(v: Value) -> Verdict {
        scan(&v, &SecurityConfig::default(), Limits::default())
    }
    #[test]
    fn nested_and_serialized_values() {
        for v in [
            json!({"messages":[{"content":"password=synthetic"}]}),
            json!({"tools":[{"function":{"arguments":"{\"password\":\"synthetic\"}"}}]}),
            json!({"system":{"password":123}}),
        ] {
            assert!(matches!(
                inspect(v),
                Verdict::Detected {
                    category: Category::Password,
                    ..
                }
            ));
        }
    }
    #[test]
    fn keys_are_scanned_but_locations_never_expose_them() {
        let secret = format!("sk-proj-{}", "0123456789abcdef".repeat(3));
        let result = inspect(json!({"metadata":{secret.clone():"ordinary"}}));
        assert_eq!(
            result,
            Verdict::Detected {
                category: Category::ApiKey,
                location: "metadata.<unknown>".into(),
                matched_text: secret.clone(),
            }
        );
        // matched_text deliberately carries the credential for gated
        // diagnostics/redaction, but locations never expose raw keys —
        // asserted above by the exact location equality.
    }
    fn is_incomplete(v: &Verdict, want: IncompleteCause) -> bool {
        matches!(v, Verdict::Incomplete { cause } if *cause == want)
    }
    #[test]
    fn limits_fail_closed_with_a_named_cause() {
        let cfg = SecurityConfig::default();
        for (limits, cause) in [
            (
                Limits {
                    bytes: 0,
                    ..Limits::default()
                },
                IncompleteCause::Bytes,
            ),
            (
                Limits {
                    nodes: 0,
                    ..Limits::default()
                },
                IncompleteCause::Nodes,
            ),
            (
                Limits {
                    depth: 0,
                    ..Limits::default()
                },
                IncompleteCause::Depth,
            ),
        ] {
            let verdict = scan(&json!({"messages":["hello"]}), &cfg, limits);
            assert!(is_incomplete(&verdict, cause), "{verdict:?}");
        }
        let malformed = inspect(json!({"arguments":"{malformed"}));
        assert!(is_incomplete(
            &malformed,
            IncompleteCause::MalformedEmbeddedJson
        ));
    }
    #[test]
    fn ordinary_text_schemas_duplicates_and_parse_budget() {
        for text in [
            "[REDACTED]",
            "[INFO] build completed",
            "[docs](https://example.test)",
            "{not JSON prose}",
        ] {
            assert_eq!(inspect(json!({"content":text})), Verdict::Clean);
        }
        assert_eq!(
            inspect(json!({"arguments":"{\"password\":{\"type\":\"string\"}}"})),
            Verdict::Clean
        );
        assert!(matches!(
            inspect(
                json!({"arguments":"{\"password\":\"synthetic\",\"password\":\"<REDACTED>\"}"})
            ),
            Verdict::Incomplete {
                cause: IncompleteCause::MalformedEmbeddedJson
            }
        ));
        let limits = Limits {
            embedded_bytes: 8,
            ..Limits::default()
        };
        assert!(is_incomplete(
            &scan(
                &json!({"arguments":"[1,2,3,4,5]"}),
                &SecurityConfig::default(),
                limits
            ),
            IncompleteCause::EmbeddedBytes
        ));
        let key = "x".repeat(1000);
        assert!(is_incomplete(
            &scan(
                &json!({key:["a","b","c"]}),
                &SecurityConfig::default(),
                Limits {
                    bytes: 2500,
                    ..Limits::default()
                }
            ),
            IncompleteCause::Bytes
        ));
    }

    #[test]
    fn revision_three_regressions() {
        let duplicates = format!("{{{}\"x\":0}}", "\"x\":0,".repeat(5000));
        assert!(is_incomplete(
            &inspect(json!({"content":duplicates})),
            IncompleteCause::MalformedEmbeddedJson
        ));
        assert!(matches!(
            inspect(json!({"password":"[12345]"})),
            Verdict::Detected {
                category: Category::Password,
                ..
            }
        ));
        assert_eq!(
            inspect(json!({"arguments":"{\"accountkey\":{\"type\":\"string\"}}"})),
            Verdict::Clean
        );
        assert!(is_incomplete(
            &scan(
                &json!({"content":"{\"x\":123456789}"}),
                &SecurityConfig::default(),
                Limits {
                    embedded_bytes: 8,
                    ..Limits::default()
                }
            ),
            IncompleteCause::EmbeddedBytes
        ));
    }

    #[test]
    fn assignment_boundary_and_placeholder() {
        assert!(matches!(
            inspect(json!({"content":format!("password={}synthetic", " ".repeat(5000))})),
            Verdict::Detected { .. }
        ));
        assert_eq!(
            inspect(
                json!({"content":format!("password='<REDACTED>'; {}", "ordinary ".repeat(1000))})
            ),
            Verdict::Clean
        );
    }

    // ── redaction strategy ──

    fn redacted(v: &mut Value) -> Verdict {
        redact(v, &SecurityConfig::default(), Limits::default())
    }

    #[test]
    fn redaction_sanitizes_every_match_and_keeps_the_rest() {
        let key = format!("sk-proj-{}", "0123456789abcdef".repeat(3));
        let other = format!("ghp_{}", "0123456789abcdef".repeat(3));
        let mut v = json!({"messages":[
            {"role":"user","content":format!("my key is {key} please rotate")},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":format!("also {other} and again {key}")},
        ]});
        let verdict = redacted(&mut v);
        assert!(matches!(
            verdict,
            Verdict::Detected {
                category: Category::ApiKey,
                ..
            }
        ));
        assert_eq!(
            v["messages"][0]["content"],
            json!(format!("my key is {REDACTED} please rotate"))
        );
        assert_eq!(v["messages"][1]["content"], "ok");
        assert_eq!(
            v["messages"][2]["content"],
            json!(format!("also {REDACTED} and again {REDACTED}"))
        );
        assert!(!v.to_string().contains(&key));
        assert!(!v.to_string().contains(&other));
    }

    #[test]
    fn redaction_rewrites_embedded_tool_arguments_and_secret_keys() {
        let mut v =
            json!({"tool_calls":[{"function":{"arguments":"{\"password\":\"synthetic\"}"}}]});
        let verdict = redacted(&mut v);
        assert!(matches!(
            verdict,
            Verdict::Detected {
                category: Category::Password,
                ..
            }
        ));
        let args = v["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert_eq!(args, "{\"password\":\"[REDACTED]\"}");

        let secret_key = format!("sk-ant-{}", "0123456789abcdef".repeat(3));
        let mut v = json!({"metadata":{secret_key.clone():"value"}});
        let verdict = redacted(&mut v);
        assert!(matches!(
            verdict,
            Verdict::Detected {
                category: Category::ApiKey,
                ..
            }
        ));
        assert_eq!(v["metadata"]["[REDACTED]"], "value");
        assert!(!v.to_string().contains(&secret_key));
    }

    #[test]
    fn redaction_fail_closed_numeric_passwords_and_clean() {
        // budget exhaustion → Incomplete: a partially redacted payload is
        // never forwarded, callers fail closed exactly like `scan`
        let mut v = json!({"messages":["hello"]});
        let verdict = redact(
            &mut v,
            &SecurityConfig::default(),
            Limits {
                bytes: 0,
                ..Limits::default()
            },
        );
        assert!(matches!(
            verdict,
            Verdict::Incomplete {
                cause: IncompleteCause::Bytes
            }
        ));
        // numeric password fields become the placeholder string
        let mut v = json!({"password": 123456});
        assert!(matches!(
            redacted(&mut v),
            Verdict::Detected {
                category: Category::Password,
                ..
            }
        ));
        assert_eq!(v["password"], json!(REDACTED));
        // nothing matched → payload untouched, Clean verdict
        let mut v = json!({"content":"hello"});
        assert_eq!(redacted(&mut v), Verdict::Clean);
        assert_eq!(v, json!({"content":"hello"}));
    }

    #[test]
    fn multibyte_utf8_scan_and_redaction_preserve_surrounding_text() {
        let clean = json!({"messages":[{"content":"latency 25 ± 3 µs/KB: ok; tolerance ±= 5"}]});
        assert_eq!(inspect(clean.clone()), Verdict::Clean);
        let mut clean_redact = clean.clone();
        assert_eq!(redacted(&mut clean_redact), Verdict::Clean);
        assert_eq!(clean_redact, clean);

        let mut with_secret =
            json!({"messages":[{"content":"±password=synthetic-pass — keep ± intact"}]});
        assert!(matches!(
            redacted(&mut with_secret),
            Verdict::Detected {
                category: Category::Password,
                ..
            }
        ));
        assert_eq!(
            with_secret["messages"][0]["content"],
            json!("±password=[REDACTED] — keep ± intact")
        );
    }
}
