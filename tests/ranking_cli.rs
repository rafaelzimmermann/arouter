use serde_json::json;
use std::process::Command;

#[test]
fn offline_commands_validate_recompute_and_never_activate() {
    let dir = std::env::temp_dir().join(format!("arouter-rank-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.json");
    let bundle = json!({"schema_version":1,"candidates":[],"rules":{
        "use_case":"coding","policy":"best","pool":"ondemand","source":"suite",
        "recipe_version":"v1","workload_version":"w1","now":100,"max_evidence_age_secs":60,
        "max_price_age_secs":60,"min_samples":1,"quality_floor":70.0,"quality_gap":5.0,"max_task_usd":1.0
    }});
    std::fs::write(&input, serde_json::to_vec(&bundle).unwrap()).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_arouter"))
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap()
    };
    let path = input.to_str().unwrap();
    let build = run(&["rank", "build", path]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    assert_eq!(build.stdout, run(&["rank", "build", path]).stdout);
    let snapshot: serde_json::Value = serde_json::from_slice(&build.stdout).unwrap();
    assert_eq!(snapshot["selection"]["candidates"], json!([]));
    let explain = run(&["rank", "explain", path]);
    assert!(explain.status.success());
    let diff = run(&["rank", "diff", path, path]);
    assert!(diff.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&diff.stdout).unwrap()["candidates"],
        json!([])
    );
    let mut invalid = bundle;
    invalid["schema_version"] = json!(99);
    std::fs::write(&input, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(!run(&["rank", "build", path]).status.success());
    std::fs::write(&input, b"private-secret malformed JSON").unwrap();
    let bad = run(&["rank", "build", path]);
    assert!(!bad.status.success());
    assert!(!String::from_utf8_lossy(&bad.stderr).contains("private-secret"));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}
