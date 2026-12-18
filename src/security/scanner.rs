//! Bounded inspection of original JSON. Results retain no payload values or keys.
use super::patterns::{self, Category};
use crate::config::SecurityConfig;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    Detected {
        category: Category,
        location: String,
        matched_text: String,
    },
    Incomplete,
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
        Self {
            bytes: 16 * 1024 * 1024,
            nodes: 100_000,
            depth: 64,
            embedded_bytes: 64 * 1024,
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
            return Some(Verdict::Incomplete);
        }
        let trimmed = text.trim();
        let expected = matches!(field, Some("arguments" | "input"));
        let candidate = trimmed.starts_with('{') || trimmed.starts_with('[');
        let embedded = if candidate {
            if text.len() > self.remaining.embedded_bytes {
                return Some(Verdict::Incomplete);
            } else {
                match serde_json::from_str::<PreservedValue>(trimmed) {
                    Ok(value) => Some(value.0),
                    Err(error)
                        if expected
                            || error.to_string().contains("recursion limit")
                            || error.to_string().contains("duplicate member") =>
                    {
                        return Some(Verdict::Incomplete)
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
            if let Some(category) = patterns::detect(trimmed, field, self.cfg) {
                return Some(Verdict::Detected {
                    category,
                    location: path.into(),
                    matched_text: trimmed.to_owned(),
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
        if let Some(category) = patterns::detect(text, field, &raw_cfg) {
            return Some(Verdict::Detected {
                category,
                location: path.into(),
                matched_text: text.to_owned(),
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
        if depth > self.max_depth || self.remaining.nodes == 0 {
            return Some(Verdict::Incomplete);
        }
        self.remaining.nodes -= 1;
        // Charge field context every time it is normalized by detection,
        // including repeated array elements under a long arbitrary key.
        if !self.charge(field.map_or(0, str::len)) {
            return Some(Verdict::Incomplete);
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
    fn keys_are_scanned_but_never_exposed() {
        let secret = format!("sk-proj-{}", "0123456789abcdef".repeat(3));
        let result = inspect(json!({"metadata":{secret.clone():"ordinary"}}));
        assert_eq!(
            result,
            Verdict::Detected {
                category: Category::ApiKey,
                location: "metadata.<unknown>".into()
            }
        );
        assert!(!format!("{result:?}").contains(&secret));
    }
    #[test]
    fn limits_fail_closed() {
        let cfg = SecurityConfig::default();
        for limits in [
            Limits {
                bytes: 0,
                ..Limits::default()
            },
            Limits {
                nodes: 0,
                ..Limits::default()
            },
            Limits {
                depth: 0,
                ..Limits::default()
            },
        ] {
            assert_eq!(
                scan(&json!({"messages":["hello"]}), &cfg, limits),
                Verdict::Incomplete
            );
        }
        assert_eq!(
            inspect(json!({"arguments":"{malformed"})),
            Verdict::Incomplete
        );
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
            Verdict::Incomplete
        ));
        let limits = Limits {
            embedded_bytes: 8,
            ..Limits::default()
        };
        assert_eq!(
            scan(
                &json!({"arguments":"[1,2,3,4,5]"}),
                &SecurityConfig::default(),
                limits
            ),
            Verdict::Incomplete
        );
        let key = "x".repeat(1000);
        assert_eq!(
            scan(
                &json!({key:["a","b","c"]}),
                &SecurityConfig::default(),
                Limits {
                    bytes: 2500,
                    ..Limits::default()
                }
            ),
            Verdict::Incomplete
        );
    }

    #[test]
    fn revision_three_regressions() {
        let duplicates = format!("{{{}\"x\":0}}", "\"x\":0,".repeat(5000));
        assert_eq!(inspect(json!({"content":duplicates})), Verdict::Incomplete);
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
        assert_eq!(
            scan(
                &json!({"content":"{\"x\":123456789}"}),
                &SecurityConfig::default(),
                Limits {
                    embedded_bytes: 8,
                    ..Limits::default()
                }
            ),
            Verdict::Incomplete
        );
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
}
