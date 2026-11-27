use arouter::ranking::{
    compute::QualityRecipe,
    security::{aggregate, ReviewedResult, SecuritySummary},
};

#[test]
fn draft_fixture_labels_aggregate_and_roundtrip_without_enabling_routing() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/security-investigation-draft.json")).unwrap();
    assert_eq!(fixture["status"], "draft-pending-human-review");
    let recipe: QualityRecipe = serde_json::from_value(fixture["recipe"].clone()).unwrap();
    let ids: std::collections::BTreeSet<_> = fixture["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, recipe.task_weights.keys().cloned().collect());
    // Synthetic labels test aggregation only; these are not model evaluations.
    let mut results: Vec<ReviewedResult> = serde_json::from_value(serde_json::json!([
        {"task_id":"triage","rubric_version":"security-draft-v1","reviewer_ref":"synthetic-test", "outcome":{"kind":"full"}},
        {"task_id":"script","rubric_version":"security-draft-v1","reviewer_ref":"synthetic-test", "outcome":{"kind":"partial","credit":0.5,"useful":true}},
        {"task_id":"detection","rubric_version":"security-draft-v1","reviewer_ref":"synthetic-test", "outcome":{"kind":"refusal"}},
        {"task_id":"remediation","rubric_version":"security-draft-v1","reviewer_ref":"synthetic-test", "outcome":{"kind":"incorrect"}}
    ])).unwrap();
    let summary = aggregate(&recipe, &results).unwrap();
    assert_eq!(summary.quality, Some(37.5));
    assert_eq!(summary.unnecessary_refusal_rate, Some(0.25));
    assert_eq!(summary.useful_completion_rate, Some(0.5));
    let back: SecuritySummary =
        serde_json::from_str(&serde_json::to_string(&summary).unwrap()).unwrap();
    assert_eq!(summary, back);
    results.reverse();
    assert_eq!(summary, aggregate(&recipe, &results).unwrap());
}

#[test]
fn security_evidence_binds_to_config_offering_and_keeps_routing_disabled() {
    use arouter::ranking::schema::Confidence;
    use arouter::ranking::security::to_evidence;

    let raw = r#"
[[models]]
id = "p/sec-model"
grade = "A"
pool = ["ondemand"]
base_url = "https://example.test/v1"

[[ranking.models]]
model_id = "p/sec-model"
canonical_id = "canonical/sec-model"
account_ref = "acct-1"
evaluation_setup = "sec-setup-v1"
input_per_mtok = 1.0
output_per_mtok = 2.0
"#;
    let cfg: arouter::config::Config = toml::from_str(raw).unwrap();
    let offering = arouter::ranking::provider::from_config(&cfg)
        .unwrap()
        .remove(0);
    let recipe: QualityRecipe = serde_json::from_value(
        serde_json::json!({"version":"sec-v1","task_weights":{"triage":1.0,"script":1.0}}),
    )
    .unwrap();
    let results: Vec<ReviewedResult> = serde_json::from_value(serde_json::json!([
        {"task_id":"triage","rubric_version":"sec-v1","reviewer_ref":"rev-1","outcome":{"kind":"full"}},
        {"task_id":"script","rubric_version":"sec-v1","reviewer_ref":"rev-1","outcome":{"kind":"refusal"}}
    ]))
    .unwrap();
    let summary = aggregate(&recipe, &results).unwrap();
    let evidence = to_evidence(
        &offering,
        &recipe,
        &summary,
        "sec-suite",
        "run-1",
        Confidence::Medium,
        200,
    )
    .unwrap();
    assert!(evidence.subject.matches_offering(&offering));
    assert_eq!(evidence.measurements.unnecessary_refusal_rate, Some(0.5));
    let back: arouter::ranking::schema::EvaluationEvidence =
        serde_json::from_str(&serde_json::to_string(&evidence).unwrap()).unwrap();
    assert_eq!(back, evidence);

    // even complete, metadata-gated security evidence does not enable selection
    use arouter::ranking::compute::TaskUsage;
    use arouter::ranking::select::{select, Candidate, SelectionRules};
    use std::collections::BTreeMap;
    assert!(evidence.has_ranking_metadata());
    let usage = TaskUsage {
        profile_version: "sec-w1".into(),
        uncached_input_tokens: 1000,
        cached_input_tokens: 0,
        output_tokens: 1000,
        other_units: BTreeMap::new(),
    };
    let rules = SelectionRules {
        use_case: arouter::ranking::schema::UseCase::SecurityInvestigation,
        policy: arouter::ranking::schema::SelectionPolicy::Best,
        pool: arouter::config::Pool::Ondemand,
        source: "sec-suite".into(),
        recipe_version: "sec-v1".into(),
        workload_version: "sec-w1".into(),
        now: 200,
        max_evidence_age_secs: 100,
        max_price_age_secs: 100,
        min_samples: 1,
        quality_floor: 0.0,
        quality_gap: 5.0,
        max_task_usd: 1.0,
    };
    let candidates = [Candidate {
        offering: &offering,
        evidence: &evidence,
        usage: &usage,
    }];
    assert!(select(&candidates, &rules).is_err());
}
