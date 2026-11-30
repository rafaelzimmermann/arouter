//! Binding guarantee between the `coding-v1` Python evaluation harness and
//! arouter's ranking/activation identity rules (plan §Task-route production
//! rollout, step 3).
//!
//! The runner derives offering ids and variant keys from
//! `contrib/evals/coding-v1/candidates.json` without reading arouter config.
//! Activation resolves those same ids through `[[ranking.models]]` mappings
//! and rejects the whole snapshot on any mismatch. These tests replay the
//! runner's derivation in Rust against `mapping.example.toml`, so a config or
//! candidate edit that would silently break activation fails here instead —
//! offline, with no provider contact and no spend.
use arouter::config::Config;
use arouter::ranking::compute::TaskUsage;
use arouter::ranking::schema::{
    Confidence, EvaluationEvidence, EvidenceCoverage, EvidenceProvenance, EvidenceSourceKind,
    EvidenceSubject, Measurements, ProviderOffering, Score, SelectionPolicy, UseCase,
};
use arouter::ranking::select::{Candidate, SelectionRules};
use arouter::ranking::snapshot::Snapshot;
use serde_json::Value;
use std::collections::BTreeMap;

const CANDIDATES: &str = include_str!("../contrib/evals/coding-v1/candidates.json");
const MAPPING: &str = include_str!("../contrib/evals/coding-v1/mapping.example.toml");

fn spec() -> Value {
    serde_json::from_str(CANDIDATES).expect("candidate spec parses")
}

fn config() -> Config {
    toml::from_str(MAPPING).expect("example mapping parses")
}

/// `json.dumps([provider, account, upstream_id], separators=(",", ":"))`
fn offering_id(candidate: &Value) -> String {
    serde_json::to_string(&[
        candidate["provider"].as_str().unwrap(),
        candidate["account"].as_str().unwrap(),
        candidate["upstream_id"].as_str().unwrap(),
    ])
    .unwrap()
}

/// Mirrors the runner's `variant_obj`: same fields, same order, explicit nulls.
/// Field order is load-bearing — `ModelVariant::key()` serializes the struct in
/// declaration order, so a reordered key never matches evidence. `serde_json::Map`
/// sorts keys, hence the explicit formatting here.
fn variant_key(candidate: &Value, evaluation_setup: &str) -> String {
    let text = |key: &str| match &candidate[key] {
        Value::String(s) => serde_json::to_string(s).unwrap(),
        _ => "null".to_string(),
    };
    let number = |key: &str| match &candidate[key] {
        Value::Number(n) => n.to_string(),
        _ => "null".to_string(),
    };
    format!(
        concat!(
            "{{\"canonical_id\":{},\"revision\":{},\"reasoning_effort\":{},",
            "\"quantization\":{},\"context_tokens\":{},\"evaluation_setup\":{}}}"
        ),
        text("canonical_id"),
        text("revision"),
        text("reasoning_effort"),
        text("quantization"),
        number("context_tokens"),
        serde_json::to_string(evaluation_setup).unwrap(),
    )
}

/// The runner's `legacy_capabilities_to_offering`, in arouter terms.
fn expected_capabilities(tokens: &[String]) -> arouter::ranking::schema::OfferingCapabilities {
    arouter::ranking::schema::OfferingCapabilities::from_legacy(tokens).unwrap()
}

fn offerings_by_model(cfg: &Config) -> BTreeMap<String, ProviderOffering> {
    arouter::ranking::provider::from_config_with_refs(cfg)
        .unwrap()
        .into_iter()
        .map(|(offering, model_id)| (model_id, offering))
        .collect()
}

#[test]
fn example_mapping_reproduces_harness_identities() {
    let spec = spec();
    let setup = spec["evaluation_setup"].as_str().unwrap();
    let cfg = config();
    let mapped = offerings_by_model(&cfg);
    let candidates = spec["candidates"].as_array().unwrap();
    assert_eq!(mapped.len(), candidates.len());

    for candidate in candidates {
        let model_id = candidate["model_id"].as_str().unwrap();
        let offering = mapped
            .get(model_id)
            .unwrap_or_else(|| panic!("{model_id} is not mapped by mapping.example.toml"));
        assert_eq!(
            offering.id(),
            offering_id(candidate),
            "{model_id} offering id"
        );
        assert_eq!(
            offering.variant_key(),
            variant_key(candidate, setup),
            "{model_id} variant key"
        );
        assert_eq!(offering.provider, candidate["provider"].as_str().unwrap());
        assert_eq!(offering.account, candidate["account"].as_str().unwrap());
        assert_eq!(
            offering.upstream_id,
            candidate["upstream_id"].as_str().unwrap()
        );
        // Prices are the evidence basis for `task_usd`; divergence silently
        // changes selection, so require exact agreement.
        assert_eq!(
            offering.pricing.uncached_input_per_mtok,
            candidate["input_per_mtok"].as_f64()
        );
        assert_eq!(
            offering.pricing.output_per_mtok,
            candidate["output_per_mtok"].as_f64()
        );
        assert_eq!(offering.pricing.currency, "USD");
        let tokens: Vec<String> = candidate["legacy_capabilities"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            offering.capabilities,
            expected_capabilities(&tokens),
            "{model_id} capabilities"
        );
        let pools: Vec<String> = candidate["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            offering
                .pools
                .iter()
                .map(|p| p.as_str().to_string())
                .collect::<Vec<_>>(),
            pools,
            "{model_id} pools"
        );
    }
}

/// Build the bundles the runner would emit (same record shape) and prove they
/// activate: `Snapshot::build` accepts the evidence, and `RouteTable::build`
/// resolves every candidate through the example mapping.
#[test]
fn harness_shaped_bundles_activate_against_example_mapping() {
    let spec = spec();
    let setup = spec["evaluation_setup"].as_str().unwrap();
    let cfg = config();
    let defaults = &spec["selection_defaults"];
    let workload = spec["workload"].clone();
    let usage: TaskUsage = serde_json::from_value(workload.clone()).unwrap();
    let now = 1_700_000_000u64;
    let candidates = spec["candidates"].as_array().unwrap();
    // Deterministic, deliberately distinct qualities: the pricier model
    // scores higher so `best` and `cheap` disagree and the test can prove
    // ordering rather than just acceptance.
    let quality = |model_id: &str| {
        if model_id.contains("v4-pro") {
            90.0
        } else {
            70.0
        }
    };

    let mut snapshots = Vec::new();
    // Own the offerings for the whole test so `Candidate` can borrow them.
    let mapped: Vec<(ProviderOffering, String)> =
        arouter::ranking::provider::from_config_with_refs(&cfg).unwrap();
    let by_id: BTreeMap<&str, usize> = mapped
        .iter()
        .enumerate()
        .map(|(i, (_, id))| (id.as_str(), i))
        .collect();
    let ordered: Vec<&ProviderOffering> = candidates
        .iter()
        .map(|c| {
            let id = c["model_id"].as_str().unwrap();
            &mapped[*by_id.get(id).expect("mapped model")].0
        })
        .collect();
    assert_eq!(
        ordered.len(),
        mapped.len(),
        "one offering per configured model"
    );

    for policy in [
        SelectionPolicy::Best,
        SelectionPolicy::Balanced,
        SelectionPolicy::Cheap,
    ] {
        let rules = SelectionRules {
            use_case: UseCase::Coding,
            policy,
            pool: arouter::config::Pool::Ondemand,
            source: "arouter-coding-eval".into(),
            recipe_version: "coding-v1".into(),
            workload_version: workload["profile_version"].as_str().unwrap().into(),
            now,
            max_evidence_age_secs: defaults["max_evidence_age_secs"].as_u64().unwrap(),
            max_price_age_secs: defaults["max_price_age_secs"].as_u64().unwrap(),
            min_samples: defaults["min_samples"].as_u64().unwrap() as usize,
            quality_floor: defaults["quality_floor"].as_f64().unwrap(),
            quality_gap: defaults["quality_gap"].as_f64().unwrap(),
            max_task_usd: defaults["max_task_usd"].as_f64().unwrap(),
        };
        let evidence: Vec<EvaluationEvidence> = candidates
            .iter()
            .zip(&ordered)
            .map(|(c, _offering)| EvaluationEvidence {
                // Exactly what the runner emits: derived ids, not config reads.
                subject: EvidenceSubject::Offering {
                    offering_id: offering_id(c),
                    variant_key: variant_key(c, setup),
                },
                use_case: UseCase::Coding,
                source: "arouter-coding-eval".into(),
                source_kind: EvidenceSourceKind::LocalEvaluation,
                recipe_version: "coding-v1".into(),
                measurements: Measurements {
                    quality: Some(Score {
                        value: quality(c["model_id"].as_str().unwrap()),
                        uncertainty: Some(5.0),
                    }),
                    samples: rules.min_samples.max(24),
                    latency_ms: Some(1000.0),
                    ..Default::default()
                },
                coverage: Some(EvidenceCoverage {
                    evaluated: 24,
                    required: 24,
                }),
                provenance: Some(EvidenceProvenance {
                    source_revision: "coding-v1-test".into(),
                    artifact_ref: "eval-coding-v1-test".into(),
                    raw_results: vec![],
                }),
                observed_at_unix: now - 60,
                confidence: Confidence::High,
            })
            .collect();

        let cands: Vec<Candidate<'_>> = ordered
            .iter()
            .zip(&evidence)
            .map(|(offering, evidence)| Candidate {
                offering,
                evidence,
                usage: &usage,
            })
            .collect();
        let snapshot = Snapshot::build(&cands, &rules).unwrap();
        assert!(
            !snapshot.selection.candidates.is_empty(),
            "{policy:?} selected nothing"
        );
        if policy == SelectionPolicy::Balanced {
            // qualities 85 / 65 with gap 8: the cheaper model is outside the
            // gap, so balanced narrows to the better one — explicit, not silent.
            assert_eq!(
                snapshot.selection.exclusions.len(),
                1,
                "balanced must explain the gap exclusion"
            );
            assert_eq!(
                snapshot.selection.exclusions[0].1,
                "outside balanced quality gap"
            );
            assert_eq!(snapshot.selection.candidates.len(), 1);
        } else {
            assert!(
                snapshot.selection.exclusions.is_empty(),
                "{policy:?} excluded candidates: {:?}",
                snapshot.selection.exclusions
            );
        }
        snapshots.push(snapshot);
    }

    // The decisive check: activation resolves every candidate through the
    // example mapping instead of dropping the route.
    let table = arouter::ranking::activation::RouteTable::build(&cfg, &snapshots)
        .expect("harness-shaped snapshots must activate against the example mapping");
    assert_eq!(table.routes().count(), 3);
    // `best` prefers the higher-quality (pricier) model; `cheap` the other.
    let best = table
        .resolve(&arouter::ranking::schema::TaskRoute::parse("arouter-coding-best").unwrap())
        .unwrap();
    let cheap = table
        .resolve(&arouter::ranking::schema::TaskRoute::parse("arouter-coding-cheap").unwrap())
        .unwrap();
    assert_eq!(best.model_ids[0], "deepseek/deepseek-v4-pro");
    assert_eq!(cheap.model_ids[0], "deepseek/deepseek-flash");
    assert_eq!(best.pool, arouter::config::Pool::Ondemand);
}
