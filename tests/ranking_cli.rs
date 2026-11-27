use serde_json::json;
use std::process::Command;

#[test]
fn offline_commands_validate_recompute_and_never_activate() {
    let dir = std::env::temp_dir().join(format!("arouter-rank-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.json");
    let input_new = dir.join("input_new.json");

    let offering = |upstream: &str, price: f64, img_price: f64| {
        json!({
            "variant": {
                "canonical_id": format!("canon/{upstream}"),
                "revision": "r1",
                "reasoning_effort": null,
                "quantization": null,
                "context_tokens": 128000,
                "evaluation_setup": "setup-v1"
            },
            "provider": "p",
            "account": "acct-1",
            "upstream_id": upstream,
            "wire": "openai",
            "pricing": {
                "currency": "USD",
                "uncached_input_per_mtok": price,
                "cached_input_per_mtok": null,
                "output_per_mtok": price,
                "other_billable": [
                    {"label": "image", "unit": "image", "price": img_price}
                ],
                "observed_at_unix": 95
            },
            "capabilities": {
                "vision": "supported",
                "reasoning": "unknown",
                "tools": "supported",
                "structured_output": "supported"
            },
            "pools": ["ondemand"],
            "profiles": []
        })
    };
    let variant_key = |upstream: &str| {
        arouter::ranking::schema::ModelVariant {
            canonical_id: format!("canon/{upstream}"),
            revision: Some("r1".into()),
            reasoning_effort: None,
            quantization: None,
            context_tokens: Some(128000),
            evaluation_setup: Some("setup-v1".into()),
        }
        .key()
    };
    let offering_id = |upstream: &str| serde_json::to_string(&("p", "acct-1", upstream)).unwrap();
    let candidate = |upstream: &str, price: f64, score: f64, observed_at: u64| {
        json!({
            "offering": offering(upstream, price, 0.01),
            "evidence": {
                "subject": {
                    "Offering": {
                        "offering_id": offering_id(upstream),
                        "variant_key": variant_key(upstream)
                    }
                },
                "use_case": "coding",
                "source": "suite",
                "source_kind": "local-evaluation",
                "recipe_version": "v1",
                "measurements": {
                    "quality": {"value": score, "uncertainty": 2.0},
                    "samples": 30
                },
                "coverage": {"evaluated": 30, "required": 30},
                "provenance": {
                    "source_revision": "rev-1",
                    "artifact_ref": "art-1",
                    "raw_results": []
                },
                "observed_at_unix": observed_at,
                "confidence": "high"
            },
            "usage": {
                "profile_version": "w1",
                "uncached_input_tokens": 1000,
                "cached_input_tokens": 0,
                "output_tokens": 1000,
                "other_units": [
                    {"label": "image", "unit": "image", "quantity": 2.0}
                ]
            }
        })
    };
    let rules = json!({
        "use_case": "coding",
        "policy": "best",
        "pool": "ondemand",
        "source": "suite",
        "recipe_version": "v1",
        "workload_version": "w1",
        "now": 100,
        "max_evidence_age_secs": 60,
        "max_price_age_secs": 60,
        "min_samples": 10,
        "quality_floor": 70.0,
        "quality_gap": 5.0,
        "max_task_usd": 1.0
    });
    let bundle_old = json!({
        "schema_version": 1,
        "rules": rules,
        "candidates": [
            candidate("alpha", 2.0, 90.0, 95),
            candidate("beta", 1.0, 82.0, 95),
            candidate("stale", 1.0, 95.0, 10)
        ]
    });
    let bundle_new = json!({
        "schema_version": 1,
        "rules": rules,
        "candidates": [
            candidate("alpha", 2.0, 84.0, 95),
            candidate("beta", 1.0, 92.0, 95),
            candidate("stale", 1.0, 95.0, 10)
        ]
    });
    std::fs::write(&input, serde_json::to_vec(&bundle_old).unwrap()).unwrap();
    std::fs::write(&input_new, serde_json::to_vec(&bundle_new).unwrap()).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_arouter"))
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap()
    };
    let p_old = input.to_str().unwrap();
    let p_new = input_new.to_str().unwrap();

    // deterministic build with populated candidates + non-token usage_units + exclusion
    let build = run(&["rank", "build", p_old]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    assert_eq!(build.stdout, run(&["rank", "build", p_old]).stdout);
    let snapshot: serde_json::Value = serde_json::from_slice(&build.stdout).unwrap();
    let ranked = snapshot["selection"]["candidates"].as_array().unwrap();
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0]["offering_id"], offering_id("alpha"));
    assert!((ranked[0]["task_usd"].as_f64().unwrap() - 0.024).abs() < 1e-9);
    let exclusions = snapshot["selection"]["exclusions"].as_array().unwrap();
    assert_eq!(exclusions.len(), 1);
    assert_eq!(exclusions[0][1], "stale or future evidence");

    // explain includes snapshot_id and selection
    let explain = run(&["rank", "explain", p_old]);
    assert!(explain.status.success());
    let explain_json: serde_json::Value = serde_json::from_slice(&explain.stdout).unwrap();
    assert!(explain_json["snapshot_id"].as_str().unwrap().len() == 64);

    // diff reports rank swap between bundles
    let diff = run(&["rank", "diff", p_old, p_new]);
    assert!(diff.status.success());
    let diff_json: serde_json::Value = serde_json::from_slice(&diff.stdout).unwrap();
    assert_eq!(diff_json["evidence_changed"], true);
    assert_eq!(diff_json["candidates"].as_array().unwrap().len(), 2);

    // Inputs remain traceable even when offsetting price/usage changes leave
    // the task cost and final ordering identical.
    let mut offsetting = bundle_old.clone();
    offsetting["candidates"][0]["offering"]["pricing"]["uncached_input_per_mtok"] = json!(4.0);
    offsetting["candidates"][0]["usage"]["uncached_input_tokens"] = json!(500);
    std::fs::write(&input_new, serde_json::to_vec(&offsetting).unwrap()).unwrap();
    let changed_build = run(&["rank", "build", p_new]);
    assert!(changed_build.status.success());
    let changed_snapshot: serde_json::Value =
        serde_json::from_slice(&changed_build.stdout).unwrap();
    assert_eq!(snapshot["schema_version"], 2);
    assert_eq!(snapshot["selection"], changed_snapshot["selection"]);
    assert_ne!(snapshot["inputs"], changed_snapshot["inputs"]);
    let offset_diff = run(&["rank", "diff", p_old, p_new]);
    assert!(offset_diff.status.success());
    let offset_diff: serde_json::Value = serde_json::from_slice(&offset_diff.stdout).unwrap();
    assert_eq!(offset_diff["inputs_changed"], true);
    assert_eq!(offset_diff["evidence_changed"], false);
    assert_eq!(offset_diff["candidates"], json!([]));

    // Excluded candidates' inputs are traced as well.
    let mut excluded_change = bundle_old.clone();
    excluded_change["candidates"][2]["offering"]["pricing"]["output_per_mtok"] = json!(9.0);
    std::fs::write(&input_new, serde_json::to_vec(&excluded_change).unwrap()).unwrap();
    let excluded_diff = run(&["rank", "diff", p_old, p_new]);
    assert!(excluded_diff.status.success());
    let excluded_diff: serde_json::Value = serde_json::from_slice(&excluded_diff.stdout).unwrap();
    assert_eq!(excluded_diff["inputs_changed"], true);
    assert_eq!(excluded_diff["candidates"], json!([]));

    // schema_version rejection
    let mut invalid = bundle_old.clone();
    invalid["schema_version"] = json!(99);
    std::fs::write(&input, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(!run(&["rank", "build", p_old]).status.success());

    // non-opaque account ref rejected
    let mut bad_acct = bundle_old.clone();
    bad_acct["candidates"][0]["offering"]["account"] = json!("https://secret@host");
    std::fs::write(&input, serde_json::to_vec(&bad_acct).unwrap()).unwrap();
    assert!(!run(&["rank", "build", p_old]).status.success());

    // unknown nested field rejected (deny_unknown_fields on schema types)
    let mut typo = bundle_old;
    typo["candidates"][0]["offering"]["pricing"]["unexpected_field"] = json!(1.0);
    std::fs::write(&input, serde_json::to_vec(&typo).unwrap()).unwrap();
    assert!(!run(&["rank", "build", p_old]).status.success());

    // malformed input never echoes secrets
    std::fs::write(&input, b"private-secret malformed JSON").unwrap();
    let bad = run(&["rank", "build", p_old]);
    assert!(!bad.status.success());
    assert!(!String::from_utf8_lossy(&bad.stderr).contains("private-secret"));

    // stdout-only: no files created beyond our two inputs
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}
