//! Offline single-pool policy selection. Caller supplies an already access- and
//! capability-filtered candidate set. Results never authorize dispatch: live
//! health, quota, scope and atomic budget checks still apply at request time.
use super::{
    compute::{task_cost_usd, TaskUsage},
    schema::*,
};
use crate::config::Pool;

pub struct Candidate<'a> {
    pub offering: &'a ProviderOffering,
    pub evidence: &'a EvaluationEvidence,
    pub usage: &'a TaskUsage,
}

/// One common comparison recipe. The first implementation deliberately requires
/// controlled evaluations with explicit uncertainty; imported confidence labels
/// do not supply an invented numeric lower bound.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectionRules {
    pub use_case: UseCase,
    pub policy: SelectionPolicy,
    pub pool: Pool,
    pub source: String,
    pub recipe_version: String,
    pub workload_version: String,
    pub now: u64,
    pub max_evidence_age_secs: u64,
    pub max_price_age_secs: u64,
    pub min_samples: usize,
    pub quality_floor: f64,
    pub quality_gap: f64,
    pub max_task_usd: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankedCandidate {
    pub offering_id: String,
    pub conservative_quality: f64,
    pub task_usd: f64,
    /// Representative observed task latency (ms) — present exactly when
    /// the `fast` policy selected on it. Other policies leave it `None`
    /// rather than inventing a latency for the record.
    pub latency_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub candidates: Vec<RankedCandidate>,
    pub exclusions: Vec<(String, String)>,
}

fn fresh(timestamp: u64, rules: &SelectionRules, max_age: u64) -> bool {
    rules
        .now
        .checked_sub(timestamp)
        .is_some_and(|age| age <= max_age)
}

fn eligible(
    candidate: &Candidate<'_>,
    rules: &SelectionRules,
) -> Result<RankedCandidate, &'static str> {
    let o = candidate.offering;
    let e = candidate.evidence;
    if !o.pools.contains(&rules.pool) {
        return Err("outside requested pool");
    }
    if !e.subject.matches_offering(o) {
        return Err("evidence identity mismatch");
    }
    if e.use_case != rules.use_case
        || e.source != rules.source
        || e.recipe_version != rules.recipe_version
    {
        return Err("incompatible evaluation recipe");
    }
    if !e.has_ranking_metadata() {
        return Err("invalid or incomplete evidence metadata");
    }
    if !fresh(e.observed_at_unix, rules, rules.max_evidence_age_secs) {
        return Err("stale or future evidence");
    }
    if e.source_kind != EvidenceSourceKind::LocalEvaluation
        || e.measurements.samples < rules.min_samples
    {
        return Err("controlled evaluation with sufficient samples required");
    }
    let score = e.measurements.quality.ok_or("missing quality")?;
    let uncertainty = score.uncertainty.ok_or("missing numeric uncertainty")?;
    let quality = (score.value - uncertainty).max(0.0);
    if quality < rules.quality_floor {
        return Err("below quality floor");
    }
    // fast orders on measured latency: unmeasured candidates are
    // excluded, never treated as zero-latency
    let latency_ms = if rules.policy == SelectionPolicy::Fast {
        match e.measurements.latency_ms {
            Some(ms) if ms.is_finite() && ms >= 0.0 => Some(ms),
            _ => return Err("latency not measured"),
        }
    } else {
        None
    };
    if candidate.usage.profile_version != rules.workload_version {
        return Err("incompatible workload profile");
    }
    if rules.pool == Pool::Ondemand && !o.pricing.complete_for_paid() {
        return Err("incomplete paid pricing");
    }
    // None denotes an explicit static/manual quote, not refreshed provider data.
    if o.pricing
        .observed_at_unix
        .is_some_and(|t| !fresh(t, rules, rules.max_price_age_secs))
    {
        return Err("stale or future pricing");
    }
    let cost = task_cost_usd(&o.pricing, candidate.usage).map_err(|_| "task cost unavailable")?;
    if cost > rules.max_task_usd {
        return Err("task cost exceeds offline budget");
    }
    Ok(RankedCandidate {
        offering_id: o.id(),
        conservative_quality: quality,
        task_usd: cost,
        latency_ms,
    })
}

/// Rule sanity independent of the candidate set. Shared by `select` and
/// snapshot activation so a loaded snapshot can never bypass a rule the
/// selection engine would have rejected.
pub fn validate_rules(rules: &SelectionRules) -> Result<(), String> {
    if rules.pool != Pool::Ondemand {
        return Err(
            "quota/local policy selection requires quota/residency tie-break integration".into(),
        );
    }
    if rules.use_case == UseCase::SecurityInvestigation {
        return Err("security selection requires reviewed refusal/completion thresholds".into());
    }
    if [
        &rules.source,
        &rules.recipe_version,
        &rules.workload_version,
    ]
    .iter()
    .any(|s| s.trim().is_empty())
        || rules.min_samples == 0
        || !rules.quality_floor.is_finite()
        || !(0.0..=100.0).contains(&rules.quality_floor)
        || !rules.quality_gap.is_finite()
        || !(0.0..=100.0).contains(&rules.quality_gap)
        || !rules.max_task_usd.is_finite()
        || rules.max_task_usd < 0.0
    {
        return Err("invalid selection rules".into());
    }
    Ok(())
}

pub fn select(candidates: &[Candidate<'_>], rules: &SelectionRules) -> Result<Selection, String> {
    validate_rules(rules)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut result = Selection {
        candidates: Vec::new(),
        exclusions: Vec::new(),
    };
    for candidate in candidates {
        let id = candidate.offering.id();
        if !seen.insert(id.clone()) {
            return Err("duplicate offering candidates".into());
        }
        match eligible(candidate, rules) {
            Ok(ranked) => result.candidates.push(ranked),
            Err(reason) => result.exclusions.push((id, reason.into())),
        }
    }
    if rules.policy == SelectionPolicy::Balanced {
        let best = result
            .candidates
            .iter()
            .map(|c| c.conservative_quality)
            .reduce(f64::max);
        if let Some(best) = best {
            result.candidates.retain(|c| {
                if c.conservative_quality < best - rules.quality_gap {
                    result
                        .exclusions
                        .push((c.offering_id.clone(), "outside balanced quality gap".into()));
                    false
                } else {
                    true
                }
            });
        }
    }
    result.candidates.sort_by(|a, b| {
        let order = match rules.policy {
            SelectionPolicy::Best => b
                .conservative_quality
                .total_cmp(&a.conservative_quality)
                .then_with(|| a.task_usd.total_cmp(&b.task_usd)),
            // fast: minimize observed latency above the quality floor;
            // the floor already gated eligibility, so it is not rescored
            SelectionPolicy::Fast => a
                .latency_ms
                .unwrap_or(f64::INFINITY)
                .total_cmp(&b.latency_ms.unwrap_or(f64::INFINITY))
                .then_with(|| a.task_usd.total_cmp(&b.task_usd)),
            // cheap/balanced: minimize estimated task cost
            _ => a.task_usd.total_cmp(&b.task_usd),
        };
        order.then_with(|| a.offering_id.cmp(&b.offering_id))
    });
    result.exclusions.sort();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn freshness_rejects_future_and_expired_timestamps() {
        let rules = SelectionRules {
            use_case: UseCase::Coding,
            policy: SelectionPolicy::Best,
            pool: Pool::Ondemand,
            source: "s".into(),
            recipe_version: "v1".into(),
            workload_version: "v1".into(),
            now: 100,
            max_evidence_age_secs: 10,
            max_price_age_secs: 10,
            min_samples: 1,
            quality_floor: 0.0,
            quality_gap: 5.0,
            max_task_usd: 1.0,
        };
        assert!(fresh(90, &rules, 10));
        assert!(!fresh(89, &rules, 10));
        assert!(!fresh(101, &rules, 10));
        assert_eq!(select(&[], &rules).unwrap().candidates.len(), 0);
        let invalid = SelectionRules {
            quality_floor: f64::NAN,
            ..rules
        };
        assert!(select(&[], &invalid).is_err());
    }
}
