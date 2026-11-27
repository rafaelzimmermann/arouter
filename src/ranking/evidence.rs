//! Evidence-source contracts. Identity resolution is explicit: an ambiguous
//! name match cannot silently share quality evidence across variants.

use super::{
    provider::Fetch,
    schema::{EvaluationEvidence, ModelVariant},
};
use futures::future::BoxFuture;

#[derive(Debug, Clone, PartialEq)]
pub enum IdentityResolution {
    Exact(ModelVariant),
    Ambiguous(Vec<ModelVariant>),
    Unknown,
}

pub trait EvaluationSource: Send + Sync {
    fn fetch_evidence(&self) -> BoxFuture<'_, Fetch<Vec<EvaluationEvidence>>>;
    fn resolve_identity(&self, source_model_id: &str) -> IdentityResolution;
}

impl super::schema::EvidenceSubject {
    /// Capture both identities at evaluation time, not at later import time.
    pub fn for_offering(offering: &super::schema::ProviderOffering) -> Self {
        Self::Offering {
            offering_id: offering.id(),
            variant_key: offering.variant_key(),
        }
    }

    /// Necessary identity check for reuse; freshness, recipe compatibility,
    /// and evidence coverage must still be checked separately. Variant-only
    /// evidence requires an explicitly mapped canonical variant.
    pub fn matches_offering(&self, offering: &super::schema::ProviderOffering) -> bool {
        match self {
            Self::Variant(key) => *key == offering.variant_key(),
            Self::Offering {
                offering_id,
                variant_key,
            } => *offering_id == offering.id() && *variant_key == offering.variant_key(),
        }
    }
}

impl EvaluationEvidence {
    /// Structural validation, not ranking eligibility: coverage/freshness and
    /// cross-record identity checks still belong to the ranking engine.
    pub fn validate(&self) -> Result<(), String> {
        use super::schema::{EvidenceSourceKind, EvidenceSubject};
        let subject = match &self.subject {
            EvidenceSubject::Variant(id) => id,
            EvidenceSubject::Offering {
                offering_id,
                variant_key,
            } => {
                if variant_key.trim().is_empty() {
                    return Err("evidence: evaluated variant key must not be blank".into());
                }
                offering_id
            }
        };
        if [subject.as_str(), &self.source, &self.recipe_version]
            .iter()
            .any(|s| s.trim().is_empty())
        {
            return Err("evidence: subject, source and recipe must not be blank".into());
        }
        if let Some(coverage) = &self.coverage {
            if coverage.required == 0 || coverage.evaluated > coverage.required {
                return Err(
                    "evidence: coverage requires a positive denominator and evaluated <= required"
                        .into(),
                );
            }
        }
        if let Some(provenance) = &self.provenance {
            if provenance.source_revision.trim().is_empty()
                || provenance.artifact_ref.trim().is_empty()
            {
                return Err(
                    "evidence: provenance requires source revision and artifact reference".into(),
                );
            }
            let mut metrics = std::collections::BTreeSet::new();
            for raw in &provenance.raw_results {
                if raw.metric.trim().is_empty()
                    || raw.unit.trim().is_empty()
                    || !raw.value.is_finite()
                    || !metrics.insert((&raw.metric, &raw.unit))
                {
                    return Err("evidence: raw measurements require unique metric/unit pairs and finite values".into());
                }
            }
        }
        let m = &self.measurements;
        if let Some(latency) = m.latency_ms {
            if !latency.is_finite() || latency < 0.0 || m.samples == 0 {
                return Err(
                    "evidence: latency requires samples and a finite nonnegative value".into(),
                );
            }
            if !matches!(self.subject, EvidenceSubject::Offering { .. }) {
                return Err("evidence: latency must attach to an offering".into());
            }
        }
        if let Some(score) = m.quality {
            if !score.value.is_finite()
                || !(0.0..=100.0).contains(&score.value)
                || score
                    .uncertainty
                    .is_some_and(|u| !u.is_finite() || !(0.0..=100.0).contains(&u))
            {
                return Err("evidence: quality and uncertainty must be finite in 0..=100".into());
            }
            if self.source_kind == EvidenceSourceKind::LocalEvaluation && m.samples == 0 {
                return Err("evidence: local quality requires samples".into());
            }
        }
        for rate in [m.unnecessary_refusal_rate, m.useful_completion_rate]
            .into_iter()
            .flatten()
        {
            if !rate.is_finite() || !(0.0..=1.0).contains(&rate) || m.samples == 0 {
                return Err(
                    "evidence: completion/refusal rates require samples and values in 0..=1".into(),
                );
            }
            if !matches!(self.subject, EvidenceSubject::Offering { .. }) {
                return Err(
                    "evidence: completion/refusal behavior must attach to an offering".into(),
                );
            }
        }
        Ok(())
    }

    /// Necessary metadata gate, not a complete eligibility decision. Identity,
    /// recipe compatibility, freshness and statistical confidence still apply.
    /// Require full common recipe coverage until partial-coverage policy exists.
    pub fn has_ranking_metadata(&self) -> bool {
        self.validate().is_ok()
            && self.measurements.quality.is_some()
            && self
                .coverage
                .as_ref()
                .is_some_and(|c| c.required > 0 && c.evaluated == c.required)
            && self.provenance.as_ref().is_some_and(|p| {
                self.source_kind != super::schema::EvidenceSourceKind::ImportedBenchmark
                    || !p.raw_results.is_empty()
            })
    }
}

#[cfg(test)]
mod tests {
    use crate::ranking::schema::*;

    fn evidence() -> EvaluationEvidence {
        EvaluationEvidence {
            subject: EvidenceSubject::Offering {
                offering_id: "account-model".into(),
                variant_key: ModelVariant::plain("model").key(),
            },
            use_case: UseCase::SecurityInvestigation,
            source: "controlled".into(),
            source_kind: EvidenceSourceKind::LocalEvaluation,
            recipe_version: "v1".into(),
            coverage: None,
            provenance: None,
            observed_at_unix: 42,
            confidence: Confidence::Low,
            measurements: Measurements {
                quality: Some(Score {
                    value: 70.0,
                    uncertainty: Some(5.0),
                }),
                samples: 10,
                unnecessary_refusal_rate: Some(0.2),
                ..Measurements::default()
            },
        }
    }

    #[test]
    fn rejects_invalid_scores_rates_and_sample_counts() {
        assert!(evidence().validate().is_ok());
        for value in [f64::NAN, f64::INFINITY, -1.0, 101.0] {
            let mut e = evidence();
            e.measurements.quality.as_mut().unwrap().value = value;
            assert!(e.validate().is_err());
            e = evidence();
            e.measurements.quality.as_mut().unwrap().uncertainty = Some(value);
            assert!(e.validate().is_err());
        }
        for rate in [f64::NAN, -0.1, 1.1] {
            let mut e = evidence();
            e.measurements.useful_completion_rate = Some(rate);
            assert!(e.validate().is_err());
        }
        let mut e = evidence();
        e.measurements.samples = 0;
        assert!(e.validate().is_err());
        e = evidence();
        e.subject = EvidenceSubject::Variant("variant".into());
        assert!(e.validate().is_err());
        e.measurements.unnecessary_refusal_rate = None;
        assert!(e.validate().is_ok());
        e.measurements = Measurements::default();
        assert!(e.validate().is_ok(), "unknown is valid, not a zero score");
    }

    #[test]
    fn latency_requires_offering_identity_samples_and_valid_values() {
        let mut e = evidence();
        e.measurements = Measurements {
            samples: 10,
            latency_ms: Some(125.0),
            ..Default::default()
        };
        assert!(e.validate().is_ok());
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            e.measurements.latency_ms = Some(invalid);
            assert!(e.validate().is_err());
        }
        e.measurements.latency_ms = Some(0.0);
        assert!(e.validate().is_ok());
        e.measurements.samples = 0;
        assert!(e.validate().is_err());
        e.measurements.samples = 10;
        e.subject = EvidenceSubject::Variant(ModelVariant::plain("model").key());
        assert!(e.validate().is_err());
        e.measurements.latency_ms = None;
        assert!(e.validate().is_ok(), "unmeasured latency remains explicit");
    }

    #[test]
    fn provenance_and_coverage_validation() {
        let mut e = evidence();
        assert!(!e.has_ranking_metadata());
        for (evaluated, required) in [(0, 0), (3, 2)] {
            e.coverage = Some(EvidenceCoverage {
                evaluated,
                required,
            });
            assert!(e.validate().is_err());
        }
        e.coverage = Some(EvidenceCoverage {
            evaluated: 2,
            required: 2,
        });
        e.provenance = Some(EvidenceProvenance {
            source_revision: "r1".into(),
            artifact_ref: "artifact-1".into(),
            raw_results: vec![],
        });
        assert!(e.has_ranking_metadata());
        for value in [f64::NAN, f64::INFINITY] {
            e.provenance.as_mut().unwrap().raw_results = vec![RawMeasurement {
                metric: "score".into(),
                unit: "points".into(),
                value,
            }];
            assert!(e.validate().is_err());
        }
        let raw = RawMeasurement {
            metric: "score".into(),
            unit: "points".into(),
            value: 12.0,
        };
        e.provenance.as_mut().unwrap().raw_results = vec![raw.clone(), raw];
        assert!(e.validate().is_err());
        e.provenance.as_mut().unwrap().raw_results.clear();
        e.provenance.as_mut().unwrap().source_revision.clear();
        assert!(e.validate().is_err());
    }

    #[test]
    fn offering_evidence_requires_both_identity_fields() {
        for (offering_id, variant_key) in [("", "variant"), ("offering", " ")] {
            let mut e = evidence();
            e.subject = EvidenceSubject::Offering {
                offering_id: offering_id.into(),
                variant_key: variant_key.into(),
            };
            assert!(e.validate().is_err());
        }
        // Old offering-only records cannot deserialize as reusable evidence.
        assert!(serde_json::from_str::<EvidenceSubject>(r#"{"Offering":"offering"}"#).is_err());
        assert!(serde_json::from_str::<EvidenceSubject>(
            r#"{"Offering":{"offering_id":"offering"}}"#
        )
        .is_err());
    }

    #[test]
    fn pricing_rejects_nonfinite_negative_and_malformed_units() {
        assert!(Pricing::unknown().validate().is_ok());
        for value in [f64::NAN, f64::INFINITY, -1.0] {
            let p = Pricing::from_costs(value, 1.0);
            assert!(p.validate().is_err());
            assert!(!p.complete_for_paid());
        }
        let mut p = Pricing::from_costs(0.0, 0.0);
        assert!(p.validate().is_ok());
        p.currency = "usd".into();
        assert!(p.validate().is_err());
        p.currency = "USD".into();
        p.other_billable.push(BillableItem {
            label: "tool".into(),
            unit: "".into(),
            price: 1.0,
        });
        assert!(p.validate().is_err());
    }
}
