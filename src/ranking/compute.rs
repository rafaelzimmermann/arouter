//! Pure offline scoring and task-cost estimation. No provider I/O, routing,
//! currency conversion, or eligibility relaxation.
use super::{schema::Pricing, usage_units};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A versioned controlled-evaluation recipe. Task IDs and weights must be
/// identical for comparisons; all task results are required, including zeros.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityRecipe {
    pub version: String,
    pub task_weights: BTreeMap<String, f64>,
}

impl QualityRecipe {
    /// Returns 100 × weighted mean. This is a point estimate, not an inferred
    /// confidence bound; uncertainty must come from the evaluation methodology.
    pub fn score(&self, results: &BTreeMap<String, f64>) -> Result<f64, String> {
        if self.version.trim().is_empty() || self.task_weights.is_empty() {
            return Err("quality recipe requires a version and tasks".into());
        }
        if self.task_weights.keys().ne(results.keys()) {
            return Err("quality results must cover exactly the recipe tasks".into());
        }
        let mut weight_sum = 0.0;
        let mut weighted_sum = 0.0;
        for (id, weight) in &self.task_weights {
            if id.trim().is_empty() || !weight.is_finite() || *weight <= 0.0 {
                return Err("quality task weights must be finite and positive".into());
            }
            let result = results[id];
            if !result.is_finite() || !(0.0..=1.0).contains(&result) {
                return Err("quality results must be finite in 0..=1".into());
            }
            weight_sum += weight;
            weighted_sum += weight * result;
        }
        if !weight_sum.is_finite() || !weighted_sum.is_finite() {
            return Err("quality aggregate overflow".into());
        }
        Ok(100.0 * (weighted_sum / weight_sum))
    }
}

/// Disjoint billable usage under a versioned workload profile. Output tokens
/// include reasoning tokens when billed as output; never add them again.
/// Non-token units are keyed by the quote's (label, unit), without conversion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskUsage {
    pub profile_version: String,
    pub uncached_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    #[serde(with = "usage_units")]
    pub other_units: BTreeMap<(String, String), f64>,
}

/// Estimate marginal USD only. Subscription quota and local capacity are not
/// converted to dollars. Unknown rates are permitted only for unused components.
/// Callers must separately enforce pricing freshness and pool/budget policy.
pub fn task_cost_usd(pricing: &Pricing, usage: &TaskUsage) -> Result<f64, String> {
    pricing.validate()?;
    if pricing.currency != "USD" || usage.profile_version.trim().is_empty() {
        return Err("task cost requires USD pricing and a versioned workload".into());
    }
    let token_cost = |tokens: u64, rate: Option<f64>| -> Result<f64, String> {
        if tokens == 0 {
            return Ok(0.0);
        }
        Ok(tokens as f64 / 1_000_000.0 * rate.ok_or("missing required token price")?)
    };
    let mut total = token_cost(usage.uncached_input_tokens, pricing.uncached_input_per_mtok)?
        + token_cost(usage.cached_input_tokens, pricing.cached_input_per_mtok)?
        + token_cost(usage.output_tokens, pricing.output_per_mtok)?;
    let mut rates = BTreeMap::new();
    for item in &pricing.other_billable {
        let key = (item.label.clone(), item.unit.clone());
        if rates.insert(key.clone(), item.price).is_some() {
            return Err("duplicate non-token price component".into());
        }
        // Explicit zero usage is required to show a known billable was considered.
        let units = usage
            .other_units
            .get(&key)
            .ok_or("missing workload usage for billable component")?;
        if !units.is_finite() || *units < 0.0 {
            return Err("billable usage must be finite and nonnegative".into());
        }
        total += units * item.price;
    }
    if usage.other_units.keys().any(|key| !rates.contains_key(key)) {
        return Err("missing price for workload billable component".into());
    }
    if !total.is_finite() {
        return Err("task cost overflow".into());
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn score_requires_common_coverage_and_valid_weights() {
        let mut recipe = QualityRecipe {
            version: "v1".into(),
            task_weights: BTreeMap::from([("a".into(), 1.0), ("b".into(), 3.0)]),
        };
        let mut results = BTreeMap::from([("a".into(), 1.0), ("b".into(), 0.0)]);
        assert_eq!(recipe.score(&results).unwrap(), 25.0);
        results.remove("b");
        assert!(recipe.score(&results).is_err());
        for invalid in [f64::NAN, f64::INFINITY, -1.0, 1.1] {
            results.insert("b".into(), invalid);
            assert!(recipe.score(&results).is_err());
        }
        results.insert("b".into(), 1.0);
        for invalid in [0.0, -1.0, f64::NAN] {
            recipe.task_weights.insert("b".into(), invalid);
            assert!(recipe.score(&results).is_err());
        }
    }

    #[test]
    fn cost_never_invents_cached_or_unknown_rates() {
        let pricing = Pricing::from_costs(2.0, 8.0);
        let mut usage = TaskUsage {
            profile_version: "v1".into(),
            uncached_input_tokens: 1000,
            cached_input_tokens: 0,
            output_tokens: 500,
            other_units: BTreeMap::new(),
        };
        assert_eq!(task_cost_usd(&pricing, &usage).unwrap(), 0.006);
        usage.cached_input_tokens = 1;
        assert!(task_cost_usd(&pricing, &usage).is_err());
        assert!(task_cost_usd(&Pricing::unknown(), &usage).is_err());
    }

    #[test]
    fn non_token_charges_require_explicit_units_and_no_duplicates() {
        use super::super::schema::BillableItem;
        let mut pricing = Pricing::from_costs(0.0, 0.0);
        pricing.other_billable.push(BillableItem {
            label: "image".into(),
            unit: "image".into(),
            price: 0.01,
        });
        let mut usage = TaskUsage {
            profile_version: "v1".into(),
            uncached_input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            other_units: BTreeMap::new(),
        };
        assert!(task_cost_usd(&pricing, &usage).is_err());
        usage
            .other_units
            .insert(("image".into(), "image".into()), 2.0);
        assert_eq!(task_cost_usd(&pricing, &usage).unwrap(), 0.02);
        pricing
            .other_billable
            .push(pricing.other_billable[0].clone());
        assert!(task_cost_usd(&pricing, &usage).is_err());
    }
}
