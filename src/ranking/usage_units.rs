//! JSON representation for billable usage keys (JSON object keys cannot be tuples).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    label: String,
    unit: String,
    quantity: f64,
}
pub fn serialize<S: Serializer>(
    values: &BTreeMap<(String, String), f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    values
        .iter()
        .map(|((label, unit), quantity)| Entry {
            label: label.clone(),
            unit: unit.clone(),
            quantity: *quantity,
        })
        .collect::<Vec<_>>()
        .serialize(serializer)
}
pub fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<(String, String), f64>, D::Error> {
    let mut result = BTreeMap::new();
    for e in Vec::<Entry>::deserialize(deserializer)? {
        if e.label.trim().is_empty()
            || e.unit.trim().is_empty()
            || !e.quantity.is_finite()
            || e.quantity < 0.0
        {
            return Err(serde::de::Error::custom("invalid billable usage"));
        }
        if result.insert((e.label, e.unit), e.quantity).is_some() {
            return Err(serde::de::Error::custom("duplicate billable usage"));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use crate::ranking::compute::TaskUsage;
    #[test]
    fn usage_json_roundtrip_and_duplicate_rejection() {
        let value = serde_json::json!({"profile_version":"v1", "uncached_input_tokens":0,
            "cached_input_tokens":0,"output_tokens":0,
            "other_units":[{"label":"image","unit":"image","quantity":2.0}]});
        let usage: TaskUsage = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&usage).unwrap(), value);
        let mut duplicate = value;
        let row = duplicate["other_units"][0].clone();
        duplicate["other_units"].as_array_mut().unwrap().push(row);
        assert!(serde_json::from_value::<TaskUsage>(duplicate).is_err());
    }
}
