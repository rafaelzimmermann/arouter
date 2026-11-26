//! Strict catalog intake for offline ranking. Unlike legacy discovery this
//! preserves partial results and never clamps invalid prices to free rates.
//! No identity inference: these rows must still be explicitly mapped to variants.
use super::{provider::Fetch, schema::Pricing};
use serde_json::Value;

pub use super::schema::{OfferingCapabilities as CatalogCapabilities, Support};

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogModel {
    pub upstream_id: String,
    pub context_tokens: Option<u64>,
    pub pricing: Pricing,
    pub capabilities: CatalogCapabilities,
}

/// Fetch a configured catalog URL. Credentials belong on the request builder,
/// not in returned records. Errors intentionally omit URLs and response bodies.
pub async fn fetch_openai_catalog(
    request: reqwest::RequestBuilder,
    observed_at_unix: u64,
) -> Fetch<Vec<CatalogModel>> {
    let response = match request
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            return Fetch::Failed {
                message: format!("catalog HTTP status {}", response.status().as_u16()),
            }
        }
        Err(_) => {
            return Fetch::Failed {
                message: "catalog transport failure".into(),
            }
        }
    };
    match response.json::<Value>().await {
        Ok(json) => parse_openai_catalog(&json, observed_at_unix),
        Err(_) => Fetch::Failed {
            message: "catalog response is not valid JSON".into(),
        },
    }
}

/// OpenAI `data` listings with optional OpenRouter per-token USD pricing.
/// Unknown pricing extensions/tiers are quarantined as unknown pricing, not
/// ignored: silently flattening a tiered quote could understate task cost.
pub fn parse_openai_catalog(json: &Value, observed_at_unix: u64) -> Fetch<Vec<CatalogModel>> {
    let Some(rows) = json.get("data").and_then(Value::as_array) else {
        return Fetch::Failed {
            message: "catalog requires a data array".into(),
        };
    };
    let mut data = Vec::new();
    let mut errors = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut duplicates = std::collections::BTreeSet::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(id) = row
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            errors.push(format!("row {index}: missing model id"));
            continue;
        };
        if id.ends_with(":batch") {
            continue;
        }
        if !seen.insert(id.to_owned()) {
            duplicates.insert(id.to_owned());
            errors.push(format!("row {index}: duplicate model identity"));
            continue;
        }
        let context_tokens = match row
            .get("context_length")
            .or_else(|| row.get("context_window"))
        {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64().filter(|n| *n > 0) {
                Some(n) => Some(n),
                None => {
                    errors.push(format!("row {index}: invalid context limit"));
                    None
                }
            },
        };
        let mut pricing = match parse_pricing(row.get("pricing")) {
            Ok(pricing) => pricing,
            Err(()) => {
                errors.push(format!("row {index}: unsupported or invalid pricing"));
                Pricing::unknown()
            }
        };
        pricing.observed_at_unix = Some(observed_at_unix);
        let capabilities = parse_capabilities(row, index, &mut errors);
        data.push(CatalogModel {
            upstream_id: id.to_owned(),
            context_tokens,
            pricing,
            capabilities,
        });
    }
    // Neither copy of an ambiguous duplicate is authoritative.
    data.retain(|row| !duplicates.contains(&row.upstream_id));
    data.sort_by(|a, b| a.upstream_id.cmp(&b.upstream_id));
    if errors.is_empty() {
        Fetch::Complete(data)
    } else {
        Fetch::Partial { data, errors }
    }
}

fn parse_capabilities(row: &Value, index: usize, errors: &mut Vec<String>) -> CatalogCapabilities {
    // These provider fields are exhaustive declarations when present. A
    // malformed declaration is unknown, never a negative support assertion.
    fn declaration<'a>(
        value: Option<&'a Value>,
        index: usize,
        field: &str,
        errors: &mut Vec<String>,
    ) -> Option<Vec<&'a str>> {
        match value {
            None | Some(Value::Null) => None,
            Some(value) => match value
                .as_array()
                .and_then(|values| values.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
            {
                Some(values) => Some(values),
                None => {
                    errors.push(format!("row {index}: invalid {field} declaration"));
                    None
                }
            },
        }
    }
    let modalities = declaration(
        row.pointer("/architecture/input_modalities"),
        index,
        "input modalities",
        errors,
    );
    let parameters = declaration(
        row.get("supported_parameters"),
        index,
        "supported parameters",
        errors,
    );
    let support = |values: &Option<Vec<&str>>, token: &str| match values {
        None => Support::Unknown,
        Some(values) if values.contains(&token) => Support::Supported,
        Some(_) => Support::Unsupported,
    };
    CatalogCapabilities {
        vision: support(&modalities, "image"),
        tools: support(&parameters, "tools"),
        // response_format alone may mean JSON mode, not schema adherence.
        structured_output: support(&parameters, "structured_outputs"),
        reasoning: support(&parameters, "reasoning"),
    }
}

fn parse_pricing(value: Option<&Value>) -> Result<Pricing, ()> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Pricing::unknown());
    };
    let object = value.as_object().ok_or(())?;
    let rate = |key: &str| -> Result<Option<f64>, ()> {
        let Some(value) = object.get(key).filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let number = match value {
            Value::String(s) => s.parse::<f64>().map_err(|_| ())?,
            Value::Number(n) => n.as_f64().ok_or(())?,
            _ => return Err(()),
        };
        let per_million = number * 1_000_000.0;
        if !per_million.is_finite() || per_million < 0.0 {
            return Err(());
        }
        Ok(Some(per_million))
    };
    for key in object.keys() {
        match key.as_str() {
            "prompt" | "completion" | "input_cache_read" => {}
            // Standard OpenRouter fields not yet represented by our cost
            // estimator. An explicit zero adds no charge regardless of unit;
            // null, malformed, or nonzero values must remain unsupported.
            "request" | "image" | "web_search" | "internal_reasoning" | "input_cache_write"
            | "audio" | "input_audio_cache" => {
                if rate(key)? != Some(0.0) {
                    return Err(());
                }
            }
            // Includes conditional/tiered pricing and unknown future fields.
            _ => return Err(()),
        }
    }
    Ok(Pricing {
        uncached_input_per_mtok: rate("prompt")?,
        output_per_mtok: rate("completion")?,
        cached_input_per_mtok: rate("input_cache_read")?,
        ..Pricing::unknown()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn capability_declarations_distinguish_unknown_from_unsupported() {
        let Fetch::Complete(rows) = parse_openai_catalog(
            &json!({"data":[
                {"id":"a-unknown"},
                {"id":"b-supported", "architecture":{"input_modalities":["text","image"]},
                    "supported_parameters":["tools","structured_outputs"]},
                {"id":"c-text", "architecture":{"input_modalities":["text"]},
                    "supported_parameters":["response_format"]}
            ]}),
            1,
        ) else {
            panic!("expected complete")
        };
        assert_eq!(rows[0].capabilities, CatalogCapabilities::default());
        assert_eq!(
            rows[1].capabilities,
            CatalogCapabilities {
                vision: Support::Supported,
                tools: Support::Supported,
                structured_output: Support::Supported,
                reasoning: Support::Unsupported,
            }
        );
        assert_eq!(
            rows[2].capabilities,
            CatalogCapabilities {
                vision: Support::Unsupported,
                tools: Support::Unsupported,
                structured_output: Support::Unsupported,
                reasoning: Support::Unsupported,
            }
        );
    }

    #[test]
    fn malformed_capabilities_are_unknown_with_partial_diagnostics() {
        let Fetch::Partial { data, errors } = parse_openai_catalog(
            &json!({"data":[
                {"id":"m", "architecture":{"input_modalities":["image",true]},
                    "supported_parameters":"tools"}
            ]}),
            1,
        ) else {
            panic!("expected partial")
        };
        assert_eq!(data[0].capabilities, CatalogCapabilities::default());
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn normalizes_units_preserves_missing_and_explicit_zero() {
        let Fetch::Complete(rows) = parse_openai_catalog(
            &json!({"data": [
                {"id":"paid", "pricing":{"prompt":"0.0000015", "completion":0.000006, "input_cache_read":"0"}},
                {"id":"unknown"}, {"id":"free", "pricing":{"prompt":"0", "completion":"0"}},
                {"id":"skip:batch"}
            ]}),
            42,
        ) else {
            panic!("expected complete catalog")
        };
        assert_eq!(rows.len(), 3);
        assert!(rows[0].pricing.complete_for_paid());
        assert_eq!(rows[1].pricing.uncached_input_per_mtok, Some(1.5));
        assert_eq!(rows[1].pricing.output_per_mtok, Some(6.0));
        assert_eq!(rows[1].pricing.cached_input_per_mtok, Some(0.0));
        assert_eq!(rows[1].pricing.observed_at_unix, Some(42));
        assert!(rows[2].pricing.is_unknown());
    }

    #[test]
    fn standard_zero_charge_fields_preserve_token_prices() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/openrouter-catalog.json"))
                .unwrap();
        let Fetch::Complete(rows) = parse_openai_catalog(&fixture, 42) else {
            panic!("standard zero charges should be supported")
        };
        assert_eq!(rows[0].pricing.uncached_input_per_mtok, Some(2.0));
        assert_eq!(rows[0].pricing.output_per_mtok, Some(8.0));
        assert_eq!(rows[0].pricing.cached_input_per_mtok, Some(0.5));
        assert!(rows[0].pricing.complete_for_paid());
        for key in [
            "request",
            "image",
            "web_search",
            "internal_reasoning",
            "input_cache_write",
            "audio",
            "input_audio_cache",
        ] {
            for value in [
                json!("0.01"),
                json!(-1),
                json!(null),
                json!("NaN"),
                json!(false),
                json!({"tier":0}),
            ] {
                let mut changed = fixture.clone();
                changed["data"][0]["pricing"][key] = value;
                let Fetch::Partial { data, .. } = parse_openai_catalog(&changed, 42) else {
                    panic!("unsupported charge must be partial")
                };
                assert!(data[0].pricing.is_unknown());
            }
        }
        for key in ["unknown_charge", "tiers"] {
            let mut changed = fixture.clone();
            changed["data"][0]["pricing"][key] = json!(0);
            assert!(matches!(
                parse_openai_catalog(&changed, 42),
                Fetch::Partial { .. }
            ));
        }
    }

    #[test]
    fn invalid_rates_and_tiers_are_not_free() {
        for pricing in [
            json!({"prompt":"NaN"}),
            json!({"prompt":"inf"}),
            json!({"prompt":"1e308"}),
            json!({"prompt":-1}),
            json!({"prompt":true}),
            json!({"prompt":"0", "completion":"0", "tiers":[]}),
        ] {
            let Fetch::Partial { data, errors } =
                parse_openai_catalog(&json!({"data":[{"id":"m", "pricing":pricing}]}), 1)
            else {
                panic!("expected partial")
            };
            assert!(data[0].pricing.is_unknown());
            assert!(!data[0].pricing.complete_for_paid());
            assert_eq!(errors.len(), 1);
        }
    }

    #[test]
    fn malformed_catalog_is_not_authoritative_empty_and_duplicates_are_quarantined() {
        assert!(matches!(
            parse_openai_catalog(&json!({}), 1),
            Fetch::Failed { .. }
        ));
        assert_eq!(
            parse_openai_catalog(&json!({"data":[]}), 1),
            Fetch::Complete(vec![])
        );
        let Fetch::Partial { data, errors } = parse_openai_catalog(
            &json!({"data":[
                {"id":"dup"}, {"id":"dup"}, {"id":"good", "context_length":-1}, null
            ]}),
            1,
        ) else {
            panic!("expected partial")
        };
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].upstream_id, "good");
        assert_eq!(data[0].context_tokens, None);
        assert_eq!(errors.len(), 3);
    }
}
