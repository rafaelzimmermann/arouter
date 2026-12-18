//! T11 evaluation (docs/secret-detection-plan.md §Rollout): run the labeled
//! corpus in `tests/fixtures/secret-detection-corpus.json` through the
//! detectors and pin the measured recall / false-positive rates. Results
//! are documented in docs/secret-detection-evaluation.md.

use arouter::config::SecurityConfig;
use arouter::security::patterns;
#[derive(serde::Deserialize)]
struct Case {
    name: String,
    text: String,
    field: Option<String>,
    /// Expected detection category for positives (metric reason label).
    category: Option<String>,
}

#[derive(serde::Deserialize)]
struct Corpus {
    positives: Vec<Case>,
    negatives: Vec<Case>,
    missed_by_design: Vec<Case>,
}

fn expected_category(case: &Case) -> patterns::Category {
    // corpus categories mirror Category::as_str (the metric contract)
    [
        (patterns::Category::ApiKey, "api_key"),
        (patterns::Category::CloudCredential, "cloud_credential"),
        (patterns::Category::Token, "token"),
        (patterns::Category::PrivateKey, "private_key"),
        (patterns::Category::Password, "password"),
        (patterns::Category::ConnectionString, "connection_string"),
        (patterns::Category::Authorization, "authorization"),
        (patterns::Category::HighEntropy, "high_entropy"),
    ]
    .into_iter()
    .find(|(_, label)| Some((*label).to_string()) == case.category)
    .map(|(c, _)| c)
    .unwrap_or_else(|| panic!("unknown corpus category: {:?}", case.category))
}

fn corpus() -> Corpus {
    let raw = include_str!("fixtures/secret-detection-corpus.json");
    serde_json::from_str(raw).unwrap()
}

#[test]
fn default_config_detects_every_labeled_positive() {
    let cfg = SecurityConfig::default();
    let c = corpus();
    let mut missed = Vec::new();
    for case in &c.positives {
        let expected = expected_category(case);
        match patterns::detect(&case.text, case.field.as_deref(), &cfg) {
            Some(matched) if matched.category == expected => {}
            other => missed.push(format!(
                "{}: expected {expected:?}, got {:?}",
                case.name,
                other.map(|m| m.category)
            )),
        }
    }
    assert!(
        missed.is_empty(),
        "recall {}%: missed {}",
        100.0 * (1.0 - missed.len() as f64 / c.positives.len() as f64),
        missed.join(", ")
    );
}

#[test]
fn default_config_has_zero_false_positives_on_labeled_negatives() {
    let cfg = SecurityConfig::default();
    let c = corpus();
    let mut hits = Vec::new();
    for case in &c.negatives {
        if let Some(matched) = patterns::detect(&case.text, case.field.as_deref(), &cfg) {
            hits.push(format!("{} ({:?})", case.name, matched.category));
        }
    }
    assert!(
        hits.is_empty(),
        "false positives: {} / {}",
        hits.join(", "),
        c.negatives.len()
    );
}

#[test]
fn entropy_toggled_on_stays_clean_on_negatives_and_catches_secret_fields() {
    // context-gated entropy: measured over the same negative corpus
    let cfg = SecurityConfig {
        detect_high_entropy: true,
        ..SecurityConfig::default()
    };
    let c = corpus();
    let mut hits = Vec::new();
    for case in &c.negatives {
        if let Some(matched) = patterns::detect(&case.text, case.field.as_deref(), &cfg) {
            hits.push(format!("{} ({:?})", case.name, matched.category));
        }
    }
    assert!(
        hits.is_empty(),
        "entropy false positives: {}",
        hits.join(", ")
    );
    // the one thing it adds: unlabelled high-entropy values under
    // secret/token-named fields
    let caught = patterns::detect(
        "Zj4kQ9pR2wX7nM8vB3cL5tY1uH6gJ0sD1aE",
        Some("client_secret"),
        &cfg,
    );
    assert_eq!(
        caught.map(|m| m.category),
        Some(patterns::Category::HighEntropy)
    );
}

#[test]
fn missed_by_design_cases_are_pinned_as_known_gaps() {
    // These stay undetected today; the assertions document the gap. If a
    // future rule starts catching one, update the corpus move it to
    // positives (and docs/secret-detection-evaluation.md).
    let cfg = SecurityConfig::default();
    let c = corpus();
    for case in &c.missed_by_design {
        assert!(
            patterns::detect(&case.text, case.field.as_deref(), &cfg).is_none(),
            "{} unexpectedly detected — move it to positives",
            case.name
        );
    }
}

#[test]
fn scanner_over_full_payloads_matches_text_level_results() {
    // The corpus texts embedded as message content must behave identically
    // through the JSON scanner (no new false positives from the walk).
    let cfg = SecurityConfig::default();
    let c = corpus();
    let mut misses = 0;
    for case in &c.positives {
        // preserve field context the same way a real payload would
        let payload = match &case.field {
            Some(field) => serde_json::json!({ field: case.text }),
            None => serde_json::Value::String(format!("see {}", case.text)),
        };
        let verdict = arouter::security::scanner::scan(
            &payload,
            &cfg,
            arouter::security::scanner::Limits::default(),
        );
        let expected = expected_category(case);
        let matched = matches!(
            verdict,
            arouter::security::scanner::Verdict::Detected { category, .. } if category == expected
        );
        if !matched {
            misses += 1;
        }
    }
    assert_eq!(misses, 0, "scanner lost positives that text-level found");
    let mut fps = 0;
    for case in &c.negatives {
        let payload = match &case.field {
            Some(field) => serde_json::json!({ field: case.text }),
            None => serde_json::Value::String(case.text.clone()),
        };
        let verdict = arouter::security::scanner::scan(
            &payload,
            &cfg,
            arouter::security::scanner::Limits::default(),
        );
        if verdict != arouter::security::scanner::Verdict::Clean {
            fps += 1;
        }
    }
    assert_eq!(fps, 0, "scanner introduced false positives");
}

#[test]
fn coding_agent_context_from_repo_sources_and_docs_stays_clean() {
    // Regression guard for live coding-agent traffic: pasting arouter's own
    // auth, admin-password, wire, config, and security production code/docs
    // into chat messages must never trigger false-positive secret blocks.
    let cfg = SecurityConfig::default();
    let patterns_prod = include_str!("../src/security/patterns.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    for (name, content) in [
        ("src/security/patterns.rs (prod)", patterns_prod),
        ("src/ops/admin.rs", include_str!("../src/ops/admin.rs")),
        ("src/ops/init.rs", include_str!("../src/ops/init.rs")),
        ("src/wire/codex.rs", include_str!("../src/wire/codex.rs")),
        (
            "config.example.toml",
            include_str!("../config.example.toml"),
        ),
        (
            "docs/secret-detection-plan.md",
            include_str!("../docs/secret-detection-plan.md"),
        ),
        (
            "docs/secret-detection-evaluation.md",
            include_str!("../docs/secret-detection-evaluation.md"),
        ),
    ] {
        let payload = serde_json::json!({
            "model": "A",
            "messages": [{"role": "user", "content": content}]
        });
        let verdict = arouter::security::scanner::scan(
            &payload,
            &cfg,
            arouter::security::scanner::Limits::default(),
        );
        assert_eq!(
            verdict,
            arouter::security::scanner::Verdict::Clean,
            "{name} triggered false positive: {verdict:?}"
        );
    }
}
