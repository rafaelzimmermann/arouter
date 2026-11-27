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
