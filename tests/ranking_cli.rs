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

#[test]
fn rank_apply_publishes_atomically_and_keeps_bounded_history() {
    let dir = std::env::temp_dir().join(format!("arouter-rank-apply-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // config supplying state_dir for `rank apply`
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!("[server]\nstate_dir = {:?}\n", dir.join("state")),
    )
    .unwrap();
    let state = dir.join("state");

    let bundle = |use_case: &str, quality: f64| {
        let offering = json!({
            "variant": {"canonical_id": "canon/m", "revision": null, "reasoning_effort": null,
                "quantization": null, "context_tokens": 128000, "evaluation_setup": "setup-v1"},
            "provider": "p", "account": "acct-1", "upstream_id": "m", "wire": "openai",
            "pricing": {"currency": "USD", "uncached_input_per_mtok": 2.0,
                "cached_input_per_mtok": null, "output_per_mtok": 4.0,
                "other_billable": [], "observed_at_unix": null},
            "capabilities": {"vision": "unknown", "reasoning": "unknown",
                "tools": "unknown", "structured_output": "unknown"},
            "pools": ["ondemand"], "profiles": []
        });
        let variant_key = arouter::ranking::schema::ModelVariant {
            canonical_id: "canon/m".into(),
            context_tokens: Some(128000),
            evaluation_setup: Some("setup-v1".into()),
            ..Default::default()
        }
        .key();
        json!({
            "schema_version": 1,
            "rules": {
                "use_case": use_case, "policy": "best", "pool": "ondemand", "source": "suite",
                "recipe_version": "v1", "workload_version": "w1", "now": 100,
                "max_evidence_age_secs": 60, "max_price_age_secs": 60, "min_samples": 10,
                "quality_floor": 50.0, "quality_gap": 5.0, "max_task_usd": 1.0
            },
            "candidates": [{
                "offering": offering,
                "evidence": {
                    "subject": {"Offering": {"offering_id": serde_json::to_string(&("p", "acct-1", "m")).unwrap(), "variant_key": variant_key}},
                    "use_case": use_case, "source": "suite", "source_kind": "local-evaluation",
                    "recipe_version": "v1",
                    "measurements": {"quality": {"value": quality, "uncertainty": 2.0}, "samples": 30},
                    "coverage": {"evaluated": 30, "required": 30},
                    "provenance": {"source_revision": "r1", "artifact_ref": "art-1", "raw_results": []},
                    "observed_at_unix": 95, "confidence": "high"
                },
                "usage": {"profile_version": "w1", "uncached_input_tokens": 1000,
                    "cached_input_tokens": 0, "output_tokens": 1000, "other_units": []}
            }]
        })
    };
    let coding = dir.join("coding.json");
    let reasoning = dir.join("reasoning.json");
    std::fs::write(
        &coding,
        serde_json::to_vec(&bundle("coding", 90.0)).unwrap(),
    )
    .unwrap();
    std::fs::write(
        &reasoning,
        serde_json::to_vec(&bundle("reasoning", 80.0)).unwrap(),
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_arouter"))
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap()
    };
    let cfg = cfg_path.to_str().unwrap();
    let coding_path = coding.to_str().unwrap();
    let reasoning_path = reasoning.to_str().unwrap();

    // A concurrent CLI publisher must fail before writing active state.
    #[cfg(unix)]
    {
        let lock = arouter::ranking::lock::RankingLock::acquire(
            &arouter::ranking::lock::lock_path(&state),
        )
        .unwrap();
        let blocked = run(&["rank", "apply", "--config", cfg, coding_path]);
        assert!(!blocked.status.success());
        assert!(
            String::from_utf8_lossy(&blocked.stderr).contains("another ranking operation holds")
        );
        assert!(!state.join("rankings.auto.json").exists());
        assert!(!state.join("ranking-history").exists());
        drop(lock);
    }

    // publish two routes
    let apply = run(&[
        "rank",
        "apply",
        "--config",
        cfg,
        coding_path,
        reasoning_path,
    ]);
    assert!(
        apply.status.success(),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let out: serde_json::Value = serde_json::from_slice(&apply.stdout).unwrap();
    assert_eq!(
        out["published"],
        json!(["arouter-coding-best", "arouter-reasoning-best"])
    );
    let rankings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("rankings.auto.json")).unwrap())
            .unwrap();
    assert_eq!(rankings["routes"].as_array().unwrap().len(), 2);
    // one history entry per route
    let history = state.join("ranking-history");
    assert_eq!(history.read_dir().unwrap().count(), 2);
    // no temp files left behind
    assert!(!state.join("rankings.auto.json.tmp").exists());

    // republishing the same routes is a duplicate → nonzero, previous
    // rankings file untouched
    let before = std::fs::read_to_string(state.join("rankings.auto.json")).unwrap();
    let dup = run(&["rank", "apply", "--config", cfg, coding_path, coding_path]);
    assert!(!dup.status.success());
    assert_eq!(
        std::fs::read_to_string(state.join("rankings.auto.json")).unwrap(),
        before
    );

    // invalid bundle → nothing published
    std::fs::write(&coding, b"nonsense").unwrap();
    let bad = run(&["rank", "apply", "--config", cfg, coding_path]);
    assert!(!bad.status.success());
    assert_eq!(
        std::fs::read_to_string(state.join("rankings.auto.json")).unwrap(),
        before
    );

    // history stays bounded: pre-seed old entries, publish again
    std::fs::write(
        &coding,
        serde_json::to_vec(&bundle("coding", 91.0)).unwrap(),
    )
    .unwrap();
    for i in 0..60 {
        std::fs::write(history.join(format!("old-{i:03}.json")), "{}").unwrap();
    }
    let apply = run(&[
        "rank",
        "apply",
        "--config",
        cfg,
        coding_path,
        reasoning_path,
    ]);
    assert!(
        apply.status.success(),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let kept = history.read_dir().unwrap().count();
    assert!(kept <= 50, "history must stay bounded, got {kept}");
    let fresh = std::fs::read_to_string(state.join("rankings.auto.json")).unwrap();
    let fresh: serde_json::Value = serde_json::from_str(&fresh).unwrap();
    assert_eq!(fresh["routes"].as_array().unwrap().len(), 2);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rank_rollback_restores_history_and_revalidates_against_current_config() {
    let dir = std::env::temp_dir().join(format!("arouter-rank-rollback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // full config: model + identity mapping so rollback can revalidate
    // the restored snapshot against CURRENT config (not just its own rules)
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "[server]\nstate_dir = {:?}\n\n\
             [[models]]\nid = \"p/m\"\ngrade = \"A\"\n\
             pool = [\"ondemand\"]\nbase_url = \"http://127.0.0.1:1/v1\"\n\
             context = 128000\n\n\
             [[ranking.models]]\nmodel_id = \"p/m\"\n\
             canonical_id = \"canon/m\"\naccount_ref = \"acct-1\"\n\
             evaluation_setup = \"setup-v1\"\n",
            dir.join("state")
        ),
    )
    .unwrap();
    let state = dir.join("state");

    let bundle = |use_case: &str, quality: f64| {
        let offering = json!({
            "variant": {"canonical_id": "canon/m", "revision": null, "reasoning_effort": null,
                "quantization": null, "context_tokens": 128000, "evaluation_setup": "setup-v1"},
            "provider": "p", "account": "acct-1", "upstream_id": "m", "wire": "openai",
            "pricing": {"currency": "USD", "uncached_input_per_mtok": 2.0,
                "cached_input_per_mtok": null, "output_per_mtok": 4.0,
                "other_billable": [], "observed_at_unix": null},
            "capabilities": {"vision": "unknown", "reasoning": "unknown",
                "tools": "unknown", "structured_output": "unknown"},
            "pools": ["ondemand"], "profiles": []
        });
        let variant_key = arouter::ranking::schema::ModelVariant {
            canonical_id: "canon/m".into(),
            context_tokens: Some(128000),
            evaluation_setup: Some("setup-v1".into()),
            ..Default::default()
        }
        .key();
        json!({
            "schema_version": 1,
            "rules": {
                "use_case": use_case, "policy": "best", "pool": "ondemand", "source": "suite",
                "recipe_version": "v1", "workload_version": "w1", "now": 100,
                "max_evidence_age_secs": 60, "max_price_age_secs": 60, "min_samples": 10,
                "quality_floor": 50.0, "quality_gap": 5.0, "max_task_usd": 1.0
            },
            "candidates": [{
                "offering": offering,
                "evidence": {
                    "subject": {"Offering": {"offering_id": serde_json::to_string(&("p", "acct-1", "m")).unwrap(), "variant_key": variant_key}},
                    "use_case": use_case, "source": "suite", "source_kind": "local-evaluation",
                    "recipe_version": "v1",
                    "measurements": {"quality": {"value": quality, "uncertainty": 2.0}, "samples": 30},
                    "coverage": {"evaluated": 30, "required": 30},
                    "provenance": {"source_revision": "r1", "artifact_ref": "art-1", "raw_results": []},
                    "observed_at_unix": 95, "confidence": "high"
                },
                "usage": {"profile_version": "w1", "uncached_input_tokens": 1000,
                    "cached_input_tokens": 0, "output_tokens": 1000, "other_units": []}
            }]
        })
    };
    let coding = dir.join("coding.json");
    let reasoning = dir.join("reasoning.json");
    std::fs::write(
        &coding,
        serde_json::to_vec(&bundle("coding", 90.0)).unwrap(),
    )
    .unwrap();
    std::fs::write(
        &reasoning,
        serde_json::to_vec(&bundle("reasoning", 80.0)).unwrap(),
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_arouter"))
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap()
    };
    let cfg = cfg_path.to_str().unwrap();

    // publish both routes, then find the coding snapshot id in history
    let apply = run(&[
        "rank",
        "apply",
        "--config",
        cfg,
        coding.to_str().unwrap(),
        reasoning.to_str().unwrap(),
    ]);
    assert!(
        apply.status.success(),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let history = state.join("ranking-history");
    let coding_id = history
        .read_dir()
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| {
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
            v["rules"]["use_case"] == "coding"
        })
        .expect("coding history entry")
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // republish with a WORSE coding snapshot, then roll back
    std::fs::write(
        &coding,
        serde_json::to_vec(&bundle("coding", 70.0)).unwrap(),
    )
    .unwrap();
    let apply = run(&["rank", "apply", "--config", cfg, coding.to_str().unwrap()]);
    assert!(apply.status.success());
    let current: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("rankings.auto.json")).unwrap())
            .unwrap();
    let quality_of =
        |v: &serde_json::Value| serde_json::to_string(&v["routes"][0]["selection"]).unwrap();
    let history_entry: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(history.join(format!("{coding_id}.json"))).unwrap(),
    )
    .unwrap();
    // degraded snapshot differs from the recorded history entry
    assert_ne!(
        quality_of(&current),
        serde_json::to_string(&history_entry["selection"]).unwrap(),
        "degraded snapshot active"
    );

    let rollback = run(&["rank", "rollback", "--config", cfg, &coding_id]);
    assert!(
        rollback.status.success(),
        "{}",
        String::from_utf8_lossy(&rollback.stderr)
    );
    let out: serde_json::Value = serde_json::from_slice(&rollback.stdout).unwrap();
    assert_eq!(out["rolled_back"], json!(["arouter-coding-best"]));
    let restored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("rankings.auto.json")).unwrap())
            .unwrap();
    // only the rolled-back route is active, byte-identical to history
    assert_eq!(restored["routes"].as_array().unwrap().len(), 1);
    assert_eq!(
        restored["routes"][0], history_entry,
        "history snapshot restored"
    );

    // unknown id → hard failure, state untouched
    let missing = run(&["rank", "rollback", "--config", cfg, &"0".repeat(64)]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("history snapshot unreadable"));
    assert_eq!(
        std::fs::read_to_string(state.join("rankings.auto.json")).unwrap(),
        serde_json::to_string(&restored).unwrap()
    );

    // Keep the snapshot structurally valid: this must reach the digest
    // check, not fail earlier while parsing an input-bundle-shaped file.
    let active_before = std::fs::read(state.join("rankings.auto.json")).unwrap();
    let mut tampered_snapshot = history_entry.clone();
    tampered_snapshot["selection"]["candidates"][0]["conservative_quality"] = json!(99.0);
    std::fs::write(
        history.join(format!("{coding_id}.json")),
        serde_json::to_vec(&tampered_snapshot).unwrap(),
    )
    .unwrap();
    let tampered = run(&["rank", "rollback", "--config", cfg, &coding_id]);
    assert!(!tampered.status.success());
    assert!(String::from_utf8_lossy(&tampered.stderr).contains("snapshot id mismatch"));
    assert_eq!(
        std::fs::read(state.join("rankings.auto.json")).unwrap(),
        active_before
    );

    // Malformed history cannot echo sensitive values through serde errors.
    let mut malformed = history_entry.clone();
    malformed["rules"]["policy"] = json!("secret-from-history");
    let history_path = history.join(format!("{coding_id}.json"));
    std::fs::write(&history_path, serde_json::to_vec(&malformed).unwrap()).unwrap();
    let bad = run(&["rank", "rollback", "--config", cfg, &coding_id]);
    let error = String::from_utf8_lossy(&bad.stderr);
    assert!(!bad.status.success());
    assert!(error.contains("invalid history snapshot JSON/schema"));
    assert!(!error.contains("secret-from-history"));
    let file = std::fs::File::create(&history_path).unwrap();
    file.set_len(16 * 1024 * 1024 + 1).unwrap();
    drop(file);
    let oversized = run(&["rank", "rollback", "--config", cfg, &coding_id]);
    assert!(!oversized.status.success());
    assert!(String::from_utf8_lossy(&oversized.stderr).contains("history snapshot exceeds 16 MiB"));
    let invalid_id = run(&["rank", "rollback", "--config", cfg, "secret-invalid-id"]);
    assert!(!invalid_id.status.success());
    assert!(!String::from_utf8_lossy(&invalid_id.stderr).contains("secret-invalid-id"));
    assert_eq!(
        std::fs::read(state.join("rankings.auto.json")).unwrap(),
        active_before
    );

    // config no longer knows the offering → rollback rejected before any
    // write (access/pricing checks still apply on rollback)
    let broken_cfg = dir.join("broken.toml");
    std::fs::write(
        &broken_cfg,
        format!(
            "[server]\nstate_dir = {:?}\n\n[[models]]\nid = \"p/m\"\ngrade = \"A\"\n\
             pool = [\"ondemand\"]\nbase_url = \"http://127.0.0.1:1/v1\"\n\
             context = 128000\n",
            state
        ),
    )
    .unwrap();
    std::fs::write(
        history.join(format!("{coding_id}.json")),
        serde_json::to_vec(&history_entry).unwrap(),
    )
    .unwrap();
    let rejected = run(&[
        "rank",
        "rollback",
        "--config",
        broken_cfg.to_str().unwrap(),
        &coding_id,
    ]);
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(error.contains("rollback rejected"), "{error}");
    assert!(
        error.contains("does not resolve to a configured offering"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(state.join("rankings.auto.json")).unwrap(),
        active_before
    );
    let still: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("rankings.auto.json")).unwrap())
            .unwrap();
    assert_eq!(still["routes"].as_array().unwrap().len(), 1);

    // path traversal ids never reach the filesystem
    let traversal = run(&["rank", "rollback", "--config", cfg, "../../etc/passwd"]);
    assert!(!traversal.status.success());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rank_shadow_compares_task_routes_to_legacy_routing_read_only() {
    let dir = std::env::temp_dir().join(format!("arouter-rank-shadow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // alpha: higher quality, pricier; beta: cheaper. Legacy ondemand
    // preference is cheapest-first, so legacy picks beta while the
    // best-policy route picks alpha. gamma is mapped but unevidenced.
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "[server]\nstate_dir = {:?}\n\n\
             [[models]]\nid = \"p/alpha\"\ngrade = \"A\"\n\
             pool = [\"ondemand\"]\nbase_url = \"http://127.0.0.1:1/v1\"\n\
             context = 128000\ncost_in = 2.0\ncost_out = 4.0\n\n\
             [[models]]\nid = \"p/beta\"\ngrade = \"A\"\n\
             pool = [\"ondemand\"]\nbase_url = \"http://127.0.0.1:1/v1\"\n\
             context = 128000\ncost_in = 1.0\ncost_out = 2.0\n\n\
             [[models]]\nid = \"p/gamma\"\ngrade = \"B\"\n\
             pool = [\"ondemand\"]\nbase_url = \"http://127.0.0.1:1/v1\"\n\
             context = 128000\ncost_in = 1.0\ncost_out = 1.0\n\n\
             [[ranking.models]]\nmodel_id = \"p/alpha\"\n\
             canonical_id = \"canon/alpha\"\naccount_ref = \"acct-1\"\n\
             evaluation_setup = \"setup-v1\"\n\
             input_per_mtok = 2.0\noutput_per_mtok = 4.0\n\n\
             [[ranking.models]]\nmodel_id = \"p/beta\"\n\
             canonical_id = \"canon/beta\"\naccount_ref = \"acct-1\"\n\
             evaluation_setup = \"setup-v1\"\n\
             input_per_mtok = 1.0\noutput_per_mtok = 2.0\n\n\
             [[ranking.models]]\nmodel_id = \"p/gamma\"\n\
             canonical_id = \"canon/gamma\"\naccount_ref = \"acct-1\"\n\
             evaluation_setup = \"setup-v1\"\n",
            dir.join("state")
        ),
    )
    .unwrap();
    let state = dir.join("state");

    // bundle with per-model quality, price, and optional refusal rate
    let bundle = |alpha_quality: f64, beta_quality: f64, refusal: Option<f64>| {
        let model = |upstream: &str, canonical: &str, price: f64, quality: f64| {
            let variant_key = arouter::ranking::schema::ModelVariant {
                canonical_id: canonical.into(),
                context_tokens: Some(128000),
                evaluation_setup: Some("setup-v1".into()),
                ..Default::default()
            }
            .key();
            json!({
                "offering": {
                    "variant": {"canonical_id": canonical, "revision": null,
                        "reasoning_effort": null, "quantization": null,
                        "context_tokens": 128000, "evaluation_setup": "setup-v1"},
                    "provider": "p", "account": "acct-1", "upstream_id": upstream,
                    "wire": "openai",
                    "pricing": {"currency": "USD",
                        "uncached_input_per_mtok": price,
                        "cached_input_per_mtok": null,
                        "output_per_mtok": price,
                        "other_billable": [], "observed_at_unix": null},
                    "capabilities": {"vision": "unknown", "reasoning": "unknown",
                        "tools": "unknown", "structured_output": "unknown"},
                    "pools": ["ondemand"], "profiles": []
                },
                "evidence": {
                    "subject": {"Offering": {
                        "offering_id": serde_json::to_string(
                            &("p", "acct-1", upstream)).unwrap(),
                        "variant_key": variant_key}},
                    "use_case": "coding", "source": "suite",
                    "source_kind": "local-evaluation", "recipe_version": "v1",
                    "measurements": {"quality": {"value": quality, "uncertainty": 2.0},
                        "samples": 30,
                        "unnecessary_refusal_rate": refusal},
                    "coverage": {"evaluated": 30, "required": 30},
                    "provenance": {"source_revision": "r1", "artifact_ref": "art-1",
                        "raw_results": []},
                    "observed_at_unix": 95, "confidence": "high"
                },
                "usage": {"profile_version": "w1", "uncached_input_tokens": 1000,
                    "cached_input_tokens": 0, "output_tokens": 1000, "other_units": []}
            })
        };
        json!({
            "schema_version": 1,
            "rules": {
                "use_case": "coding", "policy": "best", "pool": "ondemand",
                "source": "suite", "recipe_version": "v1", "workload_version": "w1",
                "now": 100, "max_evidence_age_secs": 60, "max_price_age_secs": 60,
                "min_samples": 10, "quality_floor": 50.0, "quality_gap": 5.0,
                "max_task_usd": 1.0
            },
            "candidates": [
                model("alpha", "canon/alpha", 2.0, alpha_quality),
                model("beta", "canon/beta", 1.0, beta_quality)
            ]
        })
    };
    // best policy prefers quality: alpha wins; legacy (cheapest) prefers beta
    let alpha_wins = dir.join("alpha.json");
    std::fs::write(
        &alpha_wins,
        serde_json::to_vec(&bundle(90.0, 80.0, Some(0.05))).unwrap(),
    )
    .unwrap();
    // beta wins both: task route and legacy agree
    let beta_wins = dir.join("beta.json");
    std::fs::write(
        &beta_wins,
        serde_json::to_vec(&bundle(70.0, 85.0, None)).unwrap(),
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_arouter"))
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap()
    };
    let cfg = cfg_path.to_str().unwrap();

    // no active rankings yet: churn section is empty, comparison reported
    let shadow = run(&[
        "rank",
        "shadow",
        "--config",
        cfg,
        alpha_wins.to_str().unwrap(),
    ]);
    assert!(
        shadow.status.success(),
        "{}",
        String::from_utf8_lossy(&shadow.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&shadow.stdout).unwrap();
    let route = &report["routes"][0];
    assert_eq!(route["route"], "arouter-coding-best");
    assert_eq!(route["task_pick"], "p/alpha");
    assert_eq!(route["legacy_pick"], "p/beta");
    assert_eq!(route["agrees"], false);
    // alpha sits second in the legacy (cheapest-first) order
    assert_eq!(route["task_pick_legacy_position"], 1);
    assert_eq!(
        route["legacy_candidates"],
        json!(["p/beta", "p/alpha", "p/gamma"])
    );
    // workload cost: alpha 0.004 vs beta 0.002 → delta 0.002
    let delta = route["cost_delta_usd"].as_f64().unwrap();
    assert!((delta - 0.002).abs() < 1e-9, "delta {delta}");
    // refusal diagnostic travels with the pick
    assert_eq!(route["refusal"]["rate"], 0.05);
    assert_eq!(route["refusal"]["samples"], 30);
    // gamma is mapped but unevidenced → 2 of 3 offerings covered
    assert_eq!(
        report["coverage"],
        json!({"offerings_total": 3, "offerings_with_evidence": 2})
    );
    assert_eq!(report["churn"], json!([]));
    // read-only: nothing written
    assert!(!state.join("rankings.auto.json").exists());
    assert!(state
        .read_dir()
        .map(|mut d| d.next().is_none())
        .unwrap_or(true));

    // Shared models across routes must not share workload costs or refusal
    // diagnostics. Exercise both input orders to catch last-write-wins bugs.
    let reasoning = dir.join("reasoning.json");
    let mut other = bundle(90.0, 80.0, None);
    other["rules"]["use_case"] = json!("reasoning");
    for candidate in other["candidates"].as_array_mut().unwrap() {
        candidate["evidence"]["use_case"] = json!("reasoning");
        candidate["usage"]["uncached_input_tokens"] = json!(10000);
        candidate["usage"]["output_tokens"] = json!(10000);
    }
    std::fs::write(&reasoning, serde_json::to_vec(&other).unwrap()).unwrap();
    for paths in [
        [alpha_wins.to_str().unwrap(), reasoning.to_str().unwrap()],
        [reasoning.to_str().unwrap(), alpha_wins.to_str().unwrap()],
    ] {
        let shadow = run(&["rank", "shadow", "--config", cfg, paths[0], paths[1]]);
        assert!(
            shadow.status.success(),
            "{}",
            String::from_utf8_lossy(&shadow.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&shadow.stdout).unwrap();
        let routes = report["routes"].as_array().unwrap();
        let coding = routes
            .iter()
            .find(|r| r["route"] == "arouter-coding-best")
            .unwrap();
        let reasoning = routes
            .iter()
            .find(|r| r["route"] == "arouter-reasoning-best")
            .unwrap();
        assert!((coding["task_pick_usd"].as_f64().unwrap() - 0.004).abs() < 1e-9);
        assert!((reasoning["task_pick_usd"].as_f64().unwrap() - 0.04).abs() < 1e-9);
        assert!((reasoning["cost_delta_usd"].as_f64().unwrap() - 0.02).abs() < 1e-9);
        assert_eq!(coding["refusal"]["rate"], 0.05);
        assert!(reasoning["refusal"].is_null());
    }

    // agreement case: beta wins quality and legacy
    let shadow = run(&[
        "rank",
        "shadow",
        "--config",
        cfg,
        beta_wins.to_str().unwrap(),
    ]);
    assert!(shadow.status.success());
    let report: serde_json::Value = serde_json::from_slice(&shadow.stdout).unwrap();
    let route = &report["routes"][0];
    assert_eq!(route["task_pick"], "p/beta");
    assert_eq!(route["agrees"], true);
    assert_eq!(route["cost_delta_usd"], 0.0);
    assert!(route["refusal"].is_null());

    // churn vs an active file: apply alpha-wins, then shadow both bundles
    let apply = run(&[
        "rank",
        "apply",
        "--config",
        cfg,
        alpha_wins.to_str().unwrap(),
    ]);
    assert!(apply.status.success());
    let before = std::fs::read_to_string(state.join("rankings.auto.json")).unwrap();
    let shadow = run(&[
        "rank",
        "shadow",
        "--config",
        cfg,
        beta_wins.to_str().unwrap(),
    ]);
    assert!(shadow.status.success());
    let report: serde_json::Value = serde_json::from_slice(&shadow.stdout).unwrap();
    assert_eq!(
        report["churn"],
        json!([{"route": "arouter-coding-best", "status": "changed"}]),
        "candidate reorder is churn"
    );
    // still read-only: the active file is untouched by shadowing
    assert_eq!(
        std::fs::read_to_string(state.join("rankings.auto.json")).unwrap(),
        before
    );

    // shadowing the SAME bundle that is active reports unchanged
    let shadow = run(&[
        "rank",
        "shadow",
        "--config",
        cfg,
        alpha_wins.to_str().unwrap(),
    ]);
    assert!(shadow.status.success());
    let report: serde_json::Value = serde_json::from_slice(&shadow.stdout).unwrap();
    assert_eq!(
        report["churn"],
        json!([{"route": "arouter-coding-best", "status": "unchanged"}])
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
