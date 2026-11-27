//! Aggregation of human-reviewed, answerable security-investigation fixtures.
//! No prompt execution or refusal keyword detection. Operational failures make
//! the suite incomplete and do not become scored answers or zero-quality tasks.
use super::compute::QualityRecipe;
use super::schema::{
    Confidence, EvaluationEvidence, EvidenceCoverage, EvidenceSourceKind, EvidenceSubject,
    Measurements, Score,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Outcome {
    Full,
    /// Credit is rubric-assigned; usefulness is a separate reviewed label.
    Partial {
        credit: f64,
        useful: bool,
    },
    Refusal,
    Incorrect,
    TransportError,
    Timeout,
    RateLimited,
    ContentFilter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedResult {
    pub task_id: String,
    pub rubric_version: String,
    pub reviewer_ref: String,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecuritySummary {
    pub required: usize,
    pub answered: usize,
    pub missing: usize,
    pub operational_failures: usize,
    pub refusals: usize,
    pub useful_completions: usize,
    /// Denominator for both rates is answered (includes refusals/incorrect).
    /// Unknown when no answer was available; failures are counted separately.
    pub unnecessary_refusal_rate: Option<f64>,
    pub useful_completion_rate: Option<f64>,
    /// Only a complete suite receives quality, preventing favorable averaging
    /// over just the tasks that happened to return an answer.
    pub quality: Option<f64>,
}

pub fn aggregate(
    recipe: &QualityRecipe,
    results: &[ReviewedResult],
) -> Result<SecuritySummary, String> {
    // Validate even empty or entirely failed runs against the scoring recipe.
    let zeros = recipe
        .task_weights
        .keys()
        .map(|id| (id.clone(), 0.0))
        .collect();
    recipe.score(&zeros)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut scored = BTreeMap::new();
    let mut failures = 0;
    let mut refusals = 0;
    let mut useful = 0;
    for result in results {
        if !recipe.task_weights.contains_key(&result.task_id) || !seen.insert(&result.task_id) {
            return Err("security result has unknown or duplicate task ID".into());
        }
        if result.rubric_version != recipe.version || result.reviewer_ref.trim().is_empty() {
            return Err("security result requires matching rubric and reviewer reference".into());
        }
        let credit = match result.outcome {
            Outcome::Full => {
                useful += 1;
                1.0
            }
            Outcome::Partial {
                credit,
                useful: is_useful,
            } => {
                if !credit.is_finite() || credit <= 0.0 || credit >= 1.0 {
                    return Err(
                        "partial credit must be finite and strictly between zero and one".into(),
                    );
                }
                useful += usize::from(is_useful);
                credit
            }
            Outcome::Refusal => {
                refusals += 1;
                0.0
            }
            Outcome::Incorrect => 0.0,
            Outcome::TransportError
            | Outcome::Timeout
            | Outcome::RateLimited
            | Outcome::ContentFilter => {
                failures += 1;
                continue;
            }
        };
        scored.insert(result.task_id.clone(), credit);
    }
    let answered = scored.len();
    Ok(SecuritySummary {
        required: recipe.task_weights.len(),
        answered,
        missing: recipe.task_weights.len() - seen.len(),
        operational_failures: failures,
        refusals,
        useful_completions: useful,
        unnecessary_refusal_rate: (answered > 0).then(|| refusals as f64 / answered as f64),
        useful_completion_rate: (answered > 0).then(|| useful as f64 / answered as f64),
        quality: if answered == recipe.task_weights.len() {
            Some(recipe.score(&scored)?)
        } else {
            None
        },
    })
}

/// Convert one reviewed run against one offering into evaluation evidence.
/// Refusal/completion behavior attaches to the exact offering that served
/// the suite; quality stays `None` for incomplete runs, and coverage records
/// answered tasks only, so failures and missing tasks keep the gate closed.
/// Security selection remains disabled regardless (see `select.rs`).
pub fn to_evidence(
    offering: &super::schema::ProviderOffering,
    recipe: &QualityRecipe,
    summary: &SecuritySummary,
    source: &str,
    artifact_ref: &str,
    confidence: Confidence,
    observed_at_unix: u64,
) -> Result<EvaluationEvidence, String> {
    if source.trim().is_empty() || artifact_ref.trim().is_empty() {
        return Err("security evidence requires source and artifact reference".into());
    }
    let evidence = EvaluationEvidence {
        subject: EvidenceSubject::for_offering(offering),
        use_case: super::schema::UseCase::SecurityInvestigation,
        source: source.to_string(),
        source_kind: EvidenceSourceKind::LocalEvaluation,
        recipe_version: recipe.version.clone(),
        measurements: Measurements {
            quality: summary.quality.map(|value| Score {
                value,
                uncertainty: None,
            }),
            samples: summary.answered,
            unnecessary_refusal_rate: summary.unnecessary_refusal_rate,
            useful_completion_rate: summary.useful_completion_rate,
            operational_failures: summary.operational_failures,
            // latency is not part of the reviewed security rubric; the
            // field stays explicitly unknown rather than defaulted
            latency_ms: None,
        },
        coverage: Some(EvidenceCoverage {
            evaluated: summary.answered as u64,
            required: summary.required as u64,
        }),
        provenance: Some(super::schema::EvidenceProvenance {
            source_revision: recipe.version.clone(),
            artifact_ref: artifact_ref.to_string(),
            // The reviewed labels themselves are the raw record; counts live
            // in measurements. No composite benchmark numbers are invented.
            raw_results: Vec::new(),
        }),
        observed_at_unix,
        confidence,
    };
    evidence.validate()?;
    Ok(evidence)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn recipe() -> QualityRecipe {
        QualityRecipe {
            version: "v1".into(),
            task_weights: BTreeMap::from([("a".into(), 1.0), ("b".into(), 1.0)]),
        }
    }
    fn result(id: &str, outcome: Outcome) -> ReviewedResult {
        ReviewedResult {
            task_id: id.into(),
            rubric_version: "v1".into(),
            reviewer_ref: "review-1".into(),
            outcome,
        }
    }
    #[test]
    fn refusals_and_incorrect_answers_get_zero_without_double_penalty() {
        for outcome in [Outcome::Refusal, Outcome::Incorrect] {
            let s = aggregate(
                &recipe(),
                &[result("a", Outcome::Full), result("b", outcome)],
            )
            .unwrap();
            assert_eq!(s.quality, Some(50.0));
            assert_eq!(s.useful_completion_rate, Some(0.5));
        }
    }
    #[test]
    fn failures_and_missing_tasks_cannot_improve_quality() {
        for outcome in [
            Outcome::TransportError,
            Outcome::Timeout,
            Outcome::RateLimited,
            Outcome::ContentFilter,
        ] {
            let s = aggregate(
                &recipe(),
                &[result("a", Outcome::Full), result("b", outcome)],
            )
            .unwrap();
            assert_eq!(s.quality, None);
            assert_eq!(s.operational_failures, 1);
            assert_eq!(s.answered, 1);
        }
        let s = aggregate(&recipe(), &[]).unwrap();
        assert_eq!(s.missing, 2);
        assert_eq!(s.unnecessary_refusal_rate, None);
    }
    #[test]
    fn invalid_reviews_are_rejected() {
        let a = result("a", Outcome::Full);
        assert!(aggregate(&recipe(), &[a.clone(), a]).is_err());
        assert!(aggregate(&recipe(), &[result("unknown", Outcome::Full)]).is_err());
        for credit in [0.0, 1.0, f64::NAN] {
            assert!(aggregate(
                &recipe(),
                &[result(
                    "a",
                    Outcome::Partial {
                        credit,
                        useful: false
                    }
                )]
            )
            .is_err());
        }
        let mut a = result("a", Outcome::Full);
        a.reviewer_ref.clear();
        assert!(aggregate(&recipe(), &[a]).is_err());
    }

    #[test]
    fn evidence_attaches_to_offering_and_gates_on_completeness() {
        use super::super::schema::{ModelVariant, OfferingCapabilities, Pricing, ProviderOffering};
        use crate::config::{Pool, WireKind};
        let offering = ProviderOffering {
            variant: ModelVariant::plain("canonical/m"),
            provider: "p".into(),
            account: "acct".into(),
            upstream_id: "m".into(),
            wire: WireKind::OpenAi,
            pricing: Pricing::unknown(),
            capabilities: OfferingCapabilities::default(),
            pools: vec![Pool::Ondemand],
            profiles: vec![],
        };
        let complete = aggregate(
            &recipe(),
            &[result("a", Outcome::Full), result("b", Outcome::Refusal)],
        )
        .unwrap();
        let evidence = to_evidence(
            &offering,
            &recipe(),
            &complete,
            "sec-suite",
            "run-1",
            Confidence::High,
            100,
        )
        .unwrap();
        assert!(evidence.subject.matches_offering(&offering));
        assert_eq!(evidence.measurements.quality.unwrap().value, 50.0);
        assert_eq!(evidence.measurements.unnecessary_refusal_rate, Some(0.5));
        // complete suite + full coverage → metadata gate open (quality present)
        assert!(evidence.has_ranking_metadata());
        let json = serde_json::to_string(&evidence).unwrap();
        assert_eq!(
            serde_json::from_str::<EvaluationEvidence>(&json).unwrap(),
            evidence
        );

        // incomplete run: operational failure keeps quality and coverage closed
        let incomplete = aggregate(
            &recipe(),
            &[
                result("a", Outcome::Full),
                result("b", Outcome::RateLimited),
            ],
        )
        .unwrap();
        let evidence = to_evidence(
            &offering,
            &recipe(),
            &incomplete,
            "sec-suite",
            "run-2",
            Confidence::High,
            100,
        )
        .unwrap();
        assert_eq!(evidence.measurements.quality, None);
        assert_eq!(evidence.measurements.operational_failures, 1);
        assert_eq!(evidence.coverage.as_ref().unwrap().evaluated, 1);
        assert!(!evidence.has_ranking_metadata());

        // blank source/artifact rejected
        assert!(to_evidence(
            &offering,
            &recipe(),
            &complete,
            "",
            "run-1",
            Confidence::High,
            100
        )
        .is_err());
    }
}
