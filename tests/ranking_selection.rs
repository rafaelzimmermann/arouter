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

#[test]
fn fast_policy_ranks_on_measured_latency_and_excludes_unmeasured() {
    // plan step 7: fast minimizes observed task latency above a quality
    // floor. Latency comes only from evidence — unmeasured candidates
    // are excluded, never treated as zero-latency.
    let offerings: Vec<_> = ["slow-cheap", "quick", "quickest", "unmeasured"]
        .into_iter()
        .map(|id| ProviderOffering {
            variant: ModelVariant::plain(id),
            provider: "p".into(),
            account: "a".into(),
            upstream_id: id.into(),
            wire: WireKind::OpenAi,
            pricing: Pricing::from_costs(1.0, 1.0),
            capabilities: OfferingCapabilities::default(),
            pools: vec![Pool::Ondemand],
            profiles: vec![],
        })
        .collect();
    // latency per offering (None = not measured); quality all above floor
    let latencies = [Some(800.0), Some(300.0), Some(100.0), None];
    let qualities = [95.0, 92.0, 90.0, 99.0];
    let evidence: Vec<_> = offerings
        .iter()
        .zip(latencies)
        .zip(qualities)
        .map(|((o, latency), quality)| EvaluationEvidence {
            subject: EvidenceSubject::for_offering(o),
            use_case: UseCase::Coding,
            source: "suite".into(),
            source_kind: EvidenceSourceKind::LocalEvaluation,
            recipe_version: "v1".into(),
            measurements: Measurements {
                quality: Some(Score {
                    value: quality,
                    uncertainty: Some(2.0),
                }),
                samples: 30,
                latency_ms: latency,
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
    let rules = SelectionRules {
        use_case: UseCase::Coding,
        policy: SelectionPolicy::Fast,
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
        let candidates: Vec<_> = offerings
            .iter()
            .zip(evidence)
            .map(|(offering, evidence)| Candidate {
                offering,
                evidence,
                usage: &usage,
            })
            .collect();
        select(&candidates, rules).unwrap()
    };

    let fast = run(&evidence, &rules);
    // latency order, cheapest-latency first; unmeasured excluded
    assert_eq!(fast.candidates[0].offering_id, offerings[2].id());
    assert_eq!(fast.candidates[0].latency_ms, Some(100.0));
    assert_eq!(fast.candidates[1].offering_id, offerings[1].id());
    assert_eq!(fast.candidates[2].offering_id, offerings[0].id());
    let excluded: Vec<_> = fast
        .exclusions
        .iter()
        .filter(|(id, _)| *id == offerings[3].id())
        .collect();
    assert_eq!(excluded.len(), 1);
    assert_eq!(excluded[0].1, "latency not measured");

    // A latency-only change must be explained even when policy order,
    // quality, and cost all stay unchanged.
    let build = |evidence: &[EvaluationEvidence]| {
        let candidates: Vec<_> = offerings
            .iter()
            .zip(evidence)
            .map(|(offering, evidence)| Candidate {
                offering,
                evidence,
                usage: &usage,
            })
            .collect();
        arouter::ranking::snapshot::Snapshot::build(&candidates, &rules).unwrap()
    };
    let before = build(&evidence);
    let mut slower = evidence.clone();
    slower[2].measurements.latency_ms = Some(150.0);
    let after = build(&slower);
    let change = arouter::ranking::snapshot::diff(&before, &after).unwrap();
    assert_eq!(change.candidates.len(), 1);
    let candidate = &change.candidates[0];
    assert_eq!(candidate.old_position, candidate.new_position);
    assert_eq!(candidate.old_quality, candidate.new_quality);
    assert_eq!(candidate.old_task_usd, candidate.new_task_usd);
    assert_eq!(candidate.old_latency_ms, Some(100.0));
    assert_eq!(candidate.new_latency_ms, Some(150.0));
    let json = serde_json::to_value(&change).unwrap();
    assert_eq!(json["candidates"][0]["new_latency_ms"], 150.0);
    slower[2].measurements.latency_ms = None;
    let removed = arouter::ranking::snapshot::diff(&before, &build(&slower)).unwrap();
    let removed = removed
        .candidates
        .iter()
        .find(|c| c.offering_id == offerings[2].id())
        .unwrap();
    assert_eq!(removed.old_latency_ms, Some(100.0));
    assert_eq!(removed.new_latency_ms, None);
    assert_eq!(removed.new_position, None);

    // Latency cannot transfer between offerings via a shared variant.
    // The metadata gate rejects it even when variant identity matches.
    let mut shared = evidence.clone();
    shared[2].subject = EvidenceSubject::Variant(offerings[2].variant_key());
    let rejected = run(&shared, &rules);
    assert!(rejected
        .exclusions
        .iter()
        .any(|(id, reason)| *id == offerings[2].id()
            && reason == "invalid or incomplete evidence metadata"));
    assert_eq!(rejected.candidates[0].offering_id, offerings[1].id());
    for invalid in [-1.0, f64::NAN, f64::INFINITY] {
        let mut bad = evidence.clone();
        bad[2].measurements.latency_ms = Some(invalid);
        assert!(run(&bad, &rules)
            .candidates
            .iter()
            .all(|c| c.offering_id != offerings[2].id()));
    }

    // below quality floor: still excluded under fast — the floor gates
    let mut weak = evidence.clone();
    weak[2].measurements.quality = Some(Score {
        value: 50.0,
        uncertainty: Some(2.0),
    });
    let gated = run(&weak, &rules);
    assert!(gated
        .exclusions
        .iter()
        .any(|(id, reason)| *id == offerings[2].id() && reason == "below quality floor"));
    assert_eq!(gated.candidates[0].offering_id, offerings[1].id());

    // other policies leave latency out of the record rather than copying it
    let mut best = rules.clone();
    best.policy = SelectionPolicy::Best;
    let best = run(&evidence, &best);
    assert!(best.candidates.iter().all(|c| c.latency_ms.is_none()));

    // every candidate unmeasured → exhausted, fail closed
    let mut none: Vec<EvaluationEvidence> = evidence
        .iter()
        .map(|e| {
            let mut e = e.clone();
            e.measurements.latency_ms = None;
            e
        })
        .collect();
    let exhausted = run(&none, &rules);
    assert_eq!(exhausted.candidates.len(), 0);
    assert_eq!(exhausted.exclusions.len(), none.len());
    none.clear();
    drop(none);
}
