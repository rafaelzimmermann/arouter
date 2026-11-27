//! Offline ranking configuration integration with the unchanged registry.
use arouter::{
    config::{Config, KeyStore},
    ranking::provider,
    registry::Registry,
};

const BASE: &str = r#"
[[models]]
id = "p/model"
grade = "A"
pool = ["quota"]
base_url = "https://example.test/v1"
auth = "key:do-not-persist"
"#;
const MAPPING: &str = r#"
[[ranking.models]]
model_id = "p/model"
canonical_id = "canonical/model"
account_ref = "account-1"
evaluation_setup = "tools-v1"
"#;

#[test]
fn mapping_does_not_change_serving_and_preserves_unknown_prices() {
    let legacy: Config = toml::from_str(BASE).unwrap();
    let cfg: Config = toml::from_str(&format!("{BASE}{MAPPING}")).unwrap();
    let records = provider::from_config(&cfg).unwrap();
    assert_eq!(records.len(), 1);
    assert!(!records[0].pricing.complete_for_paid());
    assert!(!serde_json::to_string(&records)
        .unwrap()
        .contains("do-not-persist"));
    assert!(provider::from_config(&legacy).unwrap().is_empty());
    let keys = KeyStore::default();
    let before = Registry::from_config(&legacy, &keys).unwrap();
    let after = Registry::from_config(&cfg, &keys).unwrap();
    let request = before.ladder.parse_request("A").unwrap();
    let ids = |r: &Registry| {
        r.attempt_list("default", "quota", &request)
            .into_iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&before), ids(&after));
    assert_eq!(after.models[0].api_key.as_deref(), Some("do-not-persist"));
    assert!(after.direct_model("arouter-coding-best").is_none());
}

#[test]
fn config_capability_knowledge_survives_offline_conversion() {
    use arouter::ranking::schema::{OfferingCapabilities, ProviderOffering, Support};
    for (declaration, vision, reasoning) in [
        ("", Support::Unknown, Support::Unknown),
        (
            "capabilities = [\"vision\"]",
            Support::Supported,
            Support::Unsupported,
        ),
        (
            "capabilities = [\"reasoning\"]",
            Support::Unsupported,
            Support::Supported,
        ),
    ] {
        let cfg: Config = toml::from_str(&format!("{BASE}\n{declaration}\n{MAPPING}")).unwrap();
        let offering = provider::from_config(&cfg).unwrap().remove(0);
        let back: ProviderOffering =
            serde_json::from_str(&serde_json::to_string(&offering).unwrap()).unwrap();
        assert_eq!(
            back.capabilities,
            OfferingCapabilities {
                vision,
                reasoning,
                tools: Support::Unknown,
                structured_output: Support::Unknown,
            }
        );
    }
    let cfg: Config =
        toml::from_str(&format!("{BASE}\ncapabilities = [\"typo\"]\n{MAPPING}")).unwrap();
    assert!(provider::from_config(&cfg).is_err());
}

#[test]
fn invalid_mappings_fail_before_records_are_created() {
    for mapping in [
        MAPPING.replace("p/model", "p/missing"),
        MAPPING.replace("account-1", "key:secret"),
        MAPPING.replace("tools-v1", ""),
        format!("{MAPPING}\ninput_per_mtok = nan"),
        format!("{MAPPING}\noutput_per_mtok = -1"),
        format!("{MAPPING}{MAPPING}"),
    ] {
        let cfg: Config = toml::from_str(&format!("{BASE}{mapping}")).unwrap();
        assert!(provider::from_config(&cfg).is_err());
    }
    assert!(toml::from_str::<Config>(&format!("{BASE}{MAPPING}\nauto_apply = true")).is_err());
}

#[test]
fn persisted_offering_evidence_is_bound_to_the_evaluated_variant() {
    use arouter::ranking::schema::*;
    let cfg: Config = toml::from_str(&format!("{BASE}{MAPPING}")).unwrap();
    let original = provider::from_config(&cfg).unwrap().remove(0);
    let evidence = EvaluationEvidence {
        subject: EvidenceSubject::for_offering(&original),
        use_case: UseCase::SecurityInvestigation,
        source: "reviewed-fixtures".into(),
        source_kind: EvidenceSourceKind::LocalEvaluation,
        recipe_version: "v1".into(),
        measurements: Measurements {
            samples: 20,
            unnecessary_refusal_rate: Some(0.1),
            useful_completion_rate: Some(0.8),
            ..Measurements::default()
        },
        coverage: None,
        provenance: None,
        observed_at_unix: 42,
        confidence: Confidence::Low,
    };
    let json = serde_json::to_string(&evidence).unwrap();
    let restored: EvaluationEvidence = serde_json::from_str(&json).unwrap();
    restored.validate().unwrap();
    assert_eq!(restored, evidence);
    assert!(restored.subject.matches_offering(&original));
    for mapping in [
        format!("{MAPPING}\nrevision = \"r2\""),
        format!("{MAPPING}\nreasoning_effort = \"high\""),
        format!("{MAPPING}\nquantization = \"q4\""),
        MAPPING.replace("tools-v1", "tools-v2"),
    ] {
        let cfg: Config = toml::from_str(&format!("{BASE}{mapping}")).unwrap();
        let changed = provider::from_config(&cfg).unwrap().remove(0);
        assert_eq!(changed.id(), original.id());
        assert!(!restored.subject.matches_offering(&changed));
    }
    let mut changed = original.clone();
    changed.account = "another-account".into();
    assert_eq!(changed.variant_key(), original.variant_key());
    assert!(!restored.subject.matches_offering(&changed));
    changed = original.clone();
    changed.pricing = Pricing::from_costs(2.0, 3.0);
    assert!(restored.subject.matches_offering(&changed));
}

#[tokio::test]
async fn http_catalog_intake_preserves_partial_failures_and_redacts_errors() {
    use arouter::ranking::{catalog::fetch_openai_catalog, provider::Fetch};
    use axum::{routing::get, Json, Router};
    let app = Router::new()
        .route(
            "/models",
            get(|| async {
                Json(serde_json::json!({"data": [
                    {"id":"priced", "pricing":{"prompt":"0.000002", "completion":"0.000004"}},
                    {"id":"bad-price", "pricing":{"prompt":"NaN"}},
                    {"id":"unpriced"}
                ]}))
            }),
        )
        .route(
            "/denied",
            get(|| async { (axum::http::StatusCode::UNAUTHORIZED, "private response") }),
        )
        .route(
            "/standard",
            get(|| async {
                Json(
                    serde_json::from_str::<serde_json::Value>(include_str!(
                        "fixtures/openrouter-catalog.json"
                    ))
                    .unwrap(),
                )
            }),
        )
        .route(
            "/auth/key",
            get(|| async {
                Json(serde_json::json!({"data":{"limit":100.0,"limit_remaining":75.0}}))
            }),
        )
        .route(
            "/failure/auth/key",
            get(|| async {
                (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    "private quota error",
                )
            }),
        )
        .route("/invalid", get(|| async { "private invalid JSON" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let standard =
        fetch_openai_catalog(client.get(format!("http://{address}/standard")), 123).await;
    let Fetch::Complete(rows) = standard else {
        panic!("standard pricing fields must not invalidate prices")
    };
    assert!(rows[0].pricing.complete_for_paid());
    assert_eq!(rows[0].pricing.uncached_input_per_mtok, Some(2.0));
    assert_eq!(rows[0].pricing.output_per_mtok, Some(8.0));
    use arouter::ranking::catalog::Support;
    assert_eq!(rows[0].capabilities.vision, Support::Unsupported);
    assert_eq!(rows[0].capabilities.tools, Support::Supported);
    assert_eq!(rows[0].capabilities.structured_output, Support::Unsupported);
    let result = fetch_openai_catalog(
        client
            .get(format!("http://{address}/models"))
            .bearer_auth("private-key"),
        123,
    )
    .await;
    let Fetch::Partial { data, errors } = result else {
        panic!("expected partial catalog")
    };
    assert_eq!(data.len(), 3);
    assert_eq!(errors.len(), 1);
    assert!(!data[0].pricing.complete_for_paid());
    assert_eq!(data[1].pricing.uncached_input_per_mtok, Some(2.0));
    assert_eq!(data[1].pricing.output_per_mtok, Some(4.0));
    assert!(data[2].pricing.is_unknown());
    assert_eq!(data[2].capabilities.vision, Support::Unknown);
    assert_eq!(data[2].capabilities.tools, Support::Unknown);
    for path in ["denied", "invalid"] {
        let result = fetch_openai_catalog(
            client.get(format!("http://{address}/{path}?key=private-key")),
            123,
        )
        .await;
        let Fetch::Failed { message } = result else {
            panic!("expected failure")
        };
        assert!(!message.contains("private"));
        assert!(!message.contains(&address.to_string()));
    }
    use arouter::ranking::{openai::OpenAiCatalogAdapter, provider::ProviderAdapter};
    let cfg: Config =
        toml::from_str(&format!("{BASE}\nname = \"example/text-model\"\n{MAPPING}")).unwrap();
    let mappings = provider::from_config(&cfg).unwrap();
    let adapter = OpenAiCatalogAdapter::refresh(
        client
            .get(format!("http://{address}/standard"))
            .bearer_auth("private-key"),
        mappings.clone(),
        456,
    )
    .await
    .unwrap();
    let Fetch::Complete(offerings) = adapter.discover_models().await else {
        panic!("expected mapped offerings")
    };
    assert_eq!(offerings.len(), 1);
    assert_eq!(offerings[0].variant, mappings[0].variant);
    assert_eq!(offerings[0].pools, mappings[0].pools);
    assert_eq!(offerings[0].pricing.observed_at_unix, Some(456));
    assert_eq!(offerings[0].capabilities.tools, Support::Supported);
    assert!(!serde_json::to_string(&offerings)
        .unwrap()
        .contains("private-key"));
    assert_eq!(
        adapter.fetch_pricing().await,
        Fetch::Complete(vec![(offerings[0].id(), offerings[0].pricing.clone())])
    );
    assert_eq!(
        adapter.fetch_capabilities().await,
        Fetch::Complete(vec![(offerings[0].id(), offerings[0].capabilities.clone())])
    );
    let missing = OpenAiCatalogAdapter::refresh(
        client.get(format!("http://{address}/models")),
        mappings,
        456,
    )
    .await
    .unwrap();
    assert!(matches!(
        missing.discover_models().await,
        Fetch::Partial { .. }
    ));
    assert!(matches!(
        missing.fetch_pricing().await,
        Fetch::Partial { .. }
    ));
    assert!(matches!(adapter.fetch_quota().await, Fetch::Unsupported));
    use arouter::{
        quotaeng::NativeKind, ranking::provider::QuotaKnowledge,
        state::ranking_quota::NativeQuotaAdapter,
    };
    let quota = NativeQuotaAdapter::new(
        adapter,
        "p".into(),
        "account-1".into(),
        NativeKind::OpenRouter,
        format!("http://{address}"),
        "private-key".into(),
        client.clone(),
    )
    .await
    .unwrap();
    let Fetch::Complete(result) = quota.fetch_quota().await else {
        panic!("expected quota")
    };
    assert_eq!(result.account, "account-1");
    assert_eq!(result.provider, "p");
    let QuotaKnowledge::Observed { windows, .. } = result.knowledge else {
        panic!("expected observation")
    };
    assert_eq!(windows[0].used_percent, 25.0);
    let quota = NativeQuotaAdapter::new(
        quota,
        "p".into(),
        "account-1".into(),
        NativeKind::OpenRouter,
        format!("http://{address}/failure"),
        "private-key".into(),
        client.clone(),
    )
    .await
    .unwrap();
    let Fetch::Failed { message } = quota.fetch_quota().await else {
        panic!("expected failure")
    };
    assert_eq!(message, "quota HTTP status 429");
    assert!(NativeQuotaAdapter::new(
        quota,
        "p".into(),
        "other-account".into(),
        NativeKind::OpenRouter,
        format!("http://{address}"),
        "private-key".into(),
        client.clone()
    )
    .await
    .is_err());
    server.abort();
    let _ = server.await;
}

#[test]
fn imported_evidence_requires_traceable_complete_coverage_after_roundtrip() {
    use arouter::ranking::schema::*;
    let fixture = serde_json::json!({
        "subject": {"Variant": "explicit-variant-key"}, "use_case": "coding",
        "source": "reviewed-import", "source_kind": "imported-benchmark",
        "recipe_version": "normalization-v1", "observed_at_unix": 42,
        "confidence": "low", "measurements": {"quality": {"value": 80.0, "uncertainty": null}},
        "coverage": {"evaluated": 2, "required": 2},
        "provenance": {"source_revision": "release-1", "artifact_ref": "import-42",
            "raw_results": [{"metric":"benchmark-score", "value":0.8, "unit":"fraction"}]}
    });
    let evidence: EvaluationEvidence = serde_json::from_value(fixture.clone()).unwrap();
    evidence.validate().unwrap();
    assert!(evidence.has_ranking_metadata());
    let back: EvaluationEvidence =
        serde_json::from_str(&serde_json::to_string(&evidence).unwrap()).unwrap();
    assert_eq!(back, evidence);
    assert!(back.has_ranking_metadata());
    for field in ["coverage", "provenance"] {
        let mut missing = fixture.clone();
        missing.as_object_mut().unwrap().remove(field);
        let missing: EvaluationEvidence = serde_json::from_value(missing).unwrap();
        missing.validate().unwrap();
        assert!(!missing.has_ranking_metadata());
    }
    let mut partial = evidence.clone();
    partial.coverage.as_mut().unwrap().evaluated = 1;
    assert!(!partial.has_ranking_metadata());
    let mut no_raw = evidence;
    no_raw.provenance.as_mut().unwrap().raw_results.clear();
    assert!(!no_raw.has_ranking_metadata());
}

#[test]
fn offline_scoring_and_cost_use_versioned_inputs() {
    use arouter::ranking::compute::{task_cost_usd, QualityRecipe, TaskUsage};
    use std::collections::BTreeMap;
    let recipe: QualityRecipe = serde_json::from_str(
        r#"{"version":"coding-v1","task_weights":{"debug":2.0,"generate":1.0}}"#,
    )
    .unwrap();
    let results = BTreeMap::from([("debug".into(), 0.5), ("generate".into(), 1.0)]);
    assert_eq!(recipe.score(&results).unwrap(), 100.0 * (2.0 / 3.0));
    let cfg: Config = toml::from_str(&format!(
        "{BASE}{MAPPING}\ninput_per_mtok = 2.0\noutput_per_mtok = 8.0"
    ))
    .unwrap();
    let offering = provider::from_config(&cfg).unwrap().remove(0);
    let usage = TaskUsage {
        profile_version: "coding-workload-v1".into(),
        uncached_input_tokens: 1000,
        cached_input_tokens: 0,
        output_tokens: 500,
        other_units: BTreeMap::new(),
    };
    assert_eq!(task_cost_usd(&offering.pricing, &usage).unwrap(), 0.006);
    let cfg: Config = toml::from_str(&format!("{BASE}{MAPPING}")).unwrap();
    assert!(task_cost_usd(&provider::from_config(&cfg).unwrap()[0].pricing, &usage).is_err());
}

#[test]
fn explicit_prices_and_setup_survive_serialization() {
    let cfg: Config = toml::from_str(&format!(
        "{BASE}{MAPPING}\ninput_per_mtok = 0.0\noutput_per_mtok = 2.0"
    ))
    .unwrap();
    let records = provider::from_config(&cfg).unwrap();
    assert!(records[0].pricing.complete_for_paid());
    let json = serde_json::to_string(&records[0]).unwrap();
    let back: arouter::ranking::schema::ProviderOffering = serde_json::from_str(&json).unwrap();
    assert_eq!(back, records[0]);
    let mut changed = back.variant.clone();
    changed.evaluation_setup = Some("tools-v2".into());
    assert_ne!(changed.key(), back.variant_key());
}
