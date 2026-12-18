//! T12 performance and resilience (docs/secret-detection-plan.md):
//! representative payload sizes, bounded work on pathological inputs,
//! and async-runtime fairness under concurrent scans. Latency numbers
//! printed here are recorded in docs/secret-detection-evaluation.md
//! §Performance. Bounds are deliberately generous (debug build, shared
//! CI machines) — they catch order-of-magnitude regressions, not jitter.

use arouter::config::SecurityConfig;
use arouter::security::scanner::{scan, IncompleteCause, Limits, Verdict};
use arouter::security::worker;
use std::time::{Duration, Instant};

/// Build a realistic chat payload of roughly `target_bytes` by repeating
/// user/assistant message pairs of ordinary prose (clean content).
fn payload_of(target_bytes: usize) -> serde_json::Value {
    // Build by parsing a repeated raw JSON string: 60k `json!` macro
    // invocations for the 10MB fixture cost more than the scan itself.
    const UNIT: &str = r#""role":"user","content":"Please review the routing table and confirm the failover order for the ondemand pool. Include the budget preflight steps and note any cooldown interactions with the quota watcher.""#;
    let msgs = (target_bytes / (UNIT.len() + 4)).max(1);
    let raw = format!(
        "{{\"model\":\"B\",\"messages\":[{{{}}}]}}",
        vec![UNIT; msgs].join("},{")
    );
    serde_json::from_str(&raw).unwrap()
}

fn bench(name: &str, payload: &serde_json::Value, limits: Limits) -> Duration {
    let cfg = SecurityConfig::default();
    let t0 = Instant::now();
    let verdict = scan(payload, &cfg, limits);
    let elapsed = t0.elapsed();
    assert_eq!(verdict, Verdict::Clean, "{name}: clean corpus input");
    println!(
        "scan[{}] {} bytes: {:?}",
        name,
        serde_json::to_vec(payload).unwrap().len(),
        elapsed
    );
    elapsed
}

#[test]
fn scan_latency_by_size_class() {
    // generous debug-build upper bounds per size class; the printed
    // numbers are the documented measurements. All classes including
    // 10MB fit the default budgets since the limits were raised.
    for (name, target, bound) in [
        ("10KB", 10 * 1024, Duration::from_millis(100)),
        ("100KB", 100 * 1024, Duration::from_millis(500)),
        ("1MB", 1024 * 1024, Duration::from_secs(2)),
        ("10MB", 10 * 1024 * 1024, Duration::from_secs(30)),
    ] {
        let payload = payload_of(target);
        let elapsed = bench(name, &payload, Limits::default());
        assert!(
            elapsed < bound,
            "{name} took {elapsed:?} (bound {bound:?}) — order-of-magnitude regression"
        );
    }
    // The raised default budgets cover 10MB contexts; an operator who
    // wants the old fail-closed behavior at any size class can lower
    // them (config test) or pass explicit limits — assert the boundary
    // still fails closed with a named cause when exceeded.
    let ten_mb = payload_of(10 * 1024 * 1024);
    let verdict = scan(
        &ten_mb,
        &SecurityConfig::default(),
        Limits {
            nodes: 100_000,
            ..Limits::default()
        },
    );
    assert!(
        matches!(
            verdict,
            Verdict::Incomplete {
                cause: IncompleteCause::Nodes
            }
        ),
        "tiny node budget must fail closed with Nodes cause: {verdict:?}"
    );
}

#[test]
fn deeply_nested_payload_fails_closed_without_recursing_forever() {
    // 10k-deep nesting: the depth budget (64) trips long before the
    // scan walks far; the answer must be Incomplete, quickly. The
    // fixture runs on a dedicated thread with a large stack because
    // serde_json's own recursive Drop needs more stack than the scan.
    let handle = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            // Value::Array directly: the json! macro clones interpolated
            // values, making incremental wrapping quadratic.
            let mut value = serde_json::Value::Null;
            for _ in 0..10_000 {
                value = serde_json::Value::Array(vec![value]);
            }
            let t0 = Instant::now();
            let verdict = scan(&value, &SecurityConfig::default(), Limits::default());
            (verdict, t0.elapsed())
        })
        .unwrap();
    let (verdict, elapsed) = handle.join().unwrap();
    assert!(
        matches!(
            verdict,
            Verdict::Incomplete {
                cause: IncompleteCause::Depth
            }
        ),
        "{verdict:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "deep nesting took {elapsed:?}"
    );
}

#[test]
fn malformed_serialized_json_and_giant_embedded_candidates_fail_closed() {
    let cfg = SecurityConfig::default();
    // expected-arguments malformed JSON
    let malformed = serde_json::json!({"tools": [
        {"type": "function", "function": {"name": "f", "arguments": "{\"password\": \"x\" not json"}}
    ]});
    assert!(
        matches!(
            scan(&malformed, &cfg, Limits::default()),
            Verdict::Incomplete {
                cause: IncompleteCause::MalformedEmbeddedJson
            }
        ),
        "malformed embedded JSON must fail closed"
    );
    // oversized bracket-leading candidate under a non-arguments field:
    // exceeds the 1 MiB default embedded-JSON cap
    let giant = format!("[{}]", "x".repeat(1_500_000));
    let oversized = serde_json::json!({"content": giant});
    assert!(
        matches!(
            scan(&oversized, &cfg, Limits::default()),
            Verdict::Incomplete {
                cause: IncompleteCause::EmbeddedBytes
            }
        ),
        "embedded candidate over the default cap must fail closed"
    );
}

#[tokio::test]
async fn concurrent_scans_do_not_starve_the_async_runtime() {
    // Payloads are built BEFORE the ticker starts so setup itself cannot
    // eat the measurement window. 16 concurrent 2MB scans (4 worker
    // permits, ~1s each in debug): the 12 waiting requests fail closed
    // via admission saturation after the 100ms bound instead of queueing.
    let cfg = SecurityConfig::default();
    let payloads: Vec<_> = (0..16).map(|_| payload_of(2 * 1024 * 1024)).collect();
    let ticks = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let ticker_ticks = ticks.clone();
    // tick every 2ms; the counter is observable while jobs are in flight
    let ticker = tokio::spawn(async move {
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(2)).await;
            ticker_ticks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let mut jobs = Vec::new();
    for payload in payloads {
        let cfg = cfg.clone();
        jobs.push(tokio::spawn(
            async move { worker::inspect(payload, cfg).await },
        ));
    }
    // The fairness assertion: while blocking scans are in flight, the
    // async ticker must actually advance — a runtime starved by the
    // scans would leave the counter at 0 until every job finished, and
    // this timeout would fire.
    let advanced = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if ticks.load(std::sync::atomic::Ordering::SeqCst) >= 5 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        advanced.is_ok(),
        "async ticker did not advance while blocking scans were in flight"
    );
    let mut overloaded = 0;
    for job in jobs {
        match job.await.unwrap() {
            Ok((_, verdict)) => assert_eq!(verdict, Verdict::Clean),
            Err(failure) => {
                assert_eq!(
                    failure,
                    worker::ScanFailure::Overloaded,
                    "saturation must surface as admission Overloaded, not {failure:?}"
                );
                overloaded += 1;
            }
        }
    }
    // more scans than permits: some must fail closed rather than queue
    assert!(overloaded >= 1, "expected saturation rejections, got none");
    ticker.await.unwrap();
}
