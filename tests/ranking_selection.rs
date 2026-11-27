use arouter::{
    config::{Pool, WireKind},
    ranking::{compute::TaskUsage, schema::*, select::*},
};
use std::collections::BTreeMap;

#[test]
fn policies_filter_evidence_and_produce_deterministic_explanations() {
    let offerings: Vec<_> = [("best", 4.0), ("balanced", 2.0), ("cheap", 1.0)]
        .into_iter()
        .map(|(id, price)| ProviderOffering {
            variant: ModelVariant::plain(id),
            provider: "p".into(),
            account: "a".into(),
            upstream_id: id.into(),
            wire: WireKind::OpenAi,
            pricing: Pricing::from_costs(price, price),
            capabilities: OfferingCapabilities::default(),
            pools: vec![Pool::Ondemand],
            profiles: vec![],
        })
        .collect();
    let mut evidence: Vec<_> = offerings
        .iter()
        .zip([95.0, 92.0, 75.0])
        .map(|(o, score)| EvaluationEvidence {
            subject: EvidenceSubject::for_offering(o),
            use_case: UseCase::Coding,
            source: "suite".into(),
            source_kind: EvidenceSourceKind::LocalEvaluation,
            recipe_version: "v1".into(),
            measurements: Measurements {
                quality: Some(Score {
                    value: score,
                    uncertainty: Some(2.0),
                }),
                samples: 30,
                ..Default::default()
            },
            coverage: Some(EvidenceCoverage {
                evaluated: 30,
                required: 30,
            }),
            provenance: Some(EvidenceProvenance {
                source_revision: "r1".into(),
                artifact_ref: "fixture-results".into(),
                raw_results: vec![],
            }),
            observed_at_unix: 100,
            confidence: Confidence::High,
        })
        .collect();
    let usage = TaskUsage {
        profile_version: "w1".into(),
        uncached_input_tokens: 1000,
        cached_input_tokens: 0,
        output_tokens: 1000,
        other_units: BTreeMap::new(),
    };
    let mut rules = SelectionRules {
        use_case: UseCase::Coding,
        policy: SelectionPolicy::Best,
        pool: Pool::Ondemand,
        source: "suite".into(),
        recipe_version: "v1".into(),
        workload_version: "w1".into(),
        now: 105,
        max_evidence_age_secs: 10,
        max_price_age_secs: 10,
        min_samples: 20,
        quality_floor: 70.0,
        quality_gap: 5.0,
        max_task_usd: 1.0,
    };
    let run = |evidence: &[EvaluationEvidence], rules: &SelectionRules| {
        let mut candidates: Vec<_> = offerings
            .iter()
            .zip(evidence)
            .map(|(offering, evidence)| Candidate {
                offering,
                evidence,
                usage: &usage,
            })
            .collect();
        let result = select(&candidates, rules).unwrap();
        candidates.reverse();
        assert_eq!(select(&candidates, rules).unwrap(), result);
        result
    };
    assert_eq!(
        run(&evidence, &rules).candidates[0].offering_id,
        offerings[0].id()
    );
    rules.policy = SelectionPolicy::Balanced;
    let balanced = run(&evidence, &rules);
    assert_eq!(balanced.candidates[0].offering_id, offerings[1].id());
    assert_eq!(balanced.exclusions[0].1, "outside balanced quality gap");
    rules.policy = SelectionPolicy::Cheap;
    assert_eq!(
        run(&evidence, &rules).candidates[0].offering_id,
        offerings[2].id()
    );
    use arouter::ranking::snapshot::{diff, Snapshot};
    let snapshot = |evidence: &[EvaluationEvidence], rules: &SelectionRules| {
        let mut candidates: Vec<_> = offerings
            .iter()
            .zip(evidence)
            .map(|(offering, evidence)| Candidate {
                offering,
                evidence,
                usage: &usage,
            })
            .collect();
        let s = Snapshot::build(&candidates, rules).unwrap();
        candidates.reverse();
        assert_eq!(
            s.id().unwrap(),
            Snapshot::build(&candidates, rules).unwrap().id().unwrap()
        );
        s
    };
    let before = snapshot(&evidence, &rules);
    let restored: Snapshot =
        serde_json::from_str(&serde_json::to_string(&before).unwrap()).unwrap();
    assert_eq!(before, restored);
    assert_eq!(before.id().unwrap(), restored.id().unwrap());
    assert!(diff(&before, &restored).unwrap().candidates.is_empty());
    let mut tighter = rules.clone();
    tighter.max_task_usd = 0.003;
    let narrowed = snapshot(&evidence, &tighter);
    let changes = diff(&before, &narrowed).unwrap();
    assert!(changes.rules_changed);
    assert_eq!(changes.candidates.len(), 2);
    assert!(changes.candidates.iter().all(|c| c.new_position.is_none()
        && c.exclusion.as_deref() == Some("task cost exceeds offline budget")));
    assert_eq!(diff(&narrowed, &before).unwrap().candidates.len(), 2);
    let mut incompatible = before.clone();
    incompatible.schema_version += 1;
    assert!(diff(&before, &incompatible).is_err());
    evidence[2].observed_at_unix = 1;
    evidence[1].subject = EvidenceSubject::Variant("wrong-variant".into());
    evidence[0]
        .measurements
        .quality
        .as_mut()
        .unwrap()
        .uncertainty = None;
    let exhausted = run(&evidence, &rules);
    assert!(exhausted.candidates.is_empty());
    assert_eq!(exhausted.exclusions.len(), 3);
    assert!(exhausted
        .exclusions
        .iter()
        .any(|(_, reason)| reason == "missing numeric uncertainty"));
    let after = snapshot(&evidence, &rules);
    let changes = diff(&before, &after).unwrap();
    assert!(changes.evidence_changed);
    assert!(changes.exclusions_changed);
    assert_eq!(changes.candidates.len(), 3);
    assert!(changes.candidates.iter().all(|c| c.new_position.is_none()));
    rules.pool = Pool::Quota;
    assert!(select(&[], &rules).is_err());
}
