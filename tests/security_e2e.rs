#![allow(clippy::field_reassign_with_default)]

//! T10 release gate (docs/secret-detection-plan.md §Release checks):
//! end-to-end secret detection through the public router with mock
//! upstreams. Every blocked case asserts ZERO remote requests; no
//! synthetic credential may appear in any response, error body or metric.

use arouter::config::{Config, KeyStore, LocalEngineConfig, ModelConfig, ProfileConfig, Strategy};
use arouter::health::{Health, HealthPolicy};
use arouter::metrics::Metrics;
use arouter::proxy;
use arouter::quota::QuotaWatcher;
use arouter::usage::UsageLog;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use http_body_util::BodyExt;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tower::ServiceExt;

static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

const JSON_BODY: &str =
    "{\"id\":\"x\",\"choices\":[{\"message\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}";

// ─────────────────────────── rig ───────────────────────────

struct TestApp {
    app: Router,
    metrics: Arc<Metrics>,
}

fn test_app(cfg: Config) -> TestApp {
    let keys = KeyStore::default();
    let dir = std::env::temp_dir().join(format!(
        "arouter-sec-e2e-{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let usage = Arc::new(UsageLog::open(dir.to_str().unwrap()).unwrap());
    let metrics = Arc::new(Metrics::new());
    let runtime = Arc::new(RwLock::new(Arc::new(
        proxy::Runtime::build(cfg, &keys).unwrap(),
    )));
    let state = proxy::AppState {
        debug_secret_logs: false,
        runtime: runtime.clone(),
        usage: usage.clone(),
        metrics: metrics.clone(),
        health: Health::new(HealthPolicy::default()),
        quota: Arc::new(QuotaWatcher::default()),
        local: Arc::new(arouter::localeng::LocalEngines::default()),
        sticky: Arc::new(arouter::localeng::StickyMap::new(0)),
        http: proxy::client(&arouter::config::TimeoutsConfig::default()),
        started: Instant::now(),
        web: Arc::new(arouter::web::Web::new(
            &arouter::config::WebConfig::default(),
            &dir,
        )),
        tokens: Arc::new(arouter::tokens::TokenStore::open(dir.to_str().unwrap()).unwrap()),
        overlay_dir: dir,
        keys: Arc::new(KeyStore::default()),
    };
    TestApp {
        app: proxy::router(state),
        metrics,
    }
}

fn model(id: &str, grade: &str, pools: &[&str], base_url: &str) -> ModelConfig {
    ModelConfig {
        id: id.into(),
        grade: grade.into(),
        pool: pools.iter().map(|s| s.to_string()).collect(),
        base_url: base_url.into(),
        ..ModelConfig::default()
    }
}

/// Mock upstream counting hits; routes `/eng/v1/chat/completions` (the
/// trusted-engine dispatch path) and `/v1/chat/completions` (remote
/// style) so one server can play either role.
async fn mock_upstream(status: StatusCode, body: &'static str) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let h2 = h.clone();
        let app = Router::new()
            .route(
                "/eng/v1/chat/completions",
                post(move || {
                    let h = h.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        ([(header::CONTENT_TYPE, "application/json")], (status, body))
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move || {
                    let h2 = h2.clone();
                    async move {
                        h2.fetch_add(1, Ordering::SeqCst);
                        ([(header::CONTENT_TYPE, "application/json")], (status, body))
                    }
                }),
            );
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), hits)
}

async fn post_json(app: &Router, path: &str, body: String) -> Response {
    let req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

async fn body_string(resp: Response) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

const SYNTHETIC_KEY: &str = "sk-proj-SYNTHETICCREDENTIALKEY1234567890abcdefghij";

fn detected_body() -> String {
    format!(
        "{{\"model\":\"B\",\"messages\":[{{\"role\":\"user\",\"content\":\"{SYNTHETIC_KEY}\"}}]}}"
    )
}

fn clean_body() -> String {
    "{\"model\":\"B\",\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}".into()
}

// ─────────────── blocked cases (strategy = "block"): zero remote requests ───────────────

#[tokio::test]
async fn blocked_requests_never_reach_any_upstream_across_routes() {
    for path in [
        "/v1/chat/completions",
        "/local/v1/chat/completions",
        "/ondemand/v1/chat/completions",
        "/v1/messages",
        "/local/v1/messages",
        "/ondemand/v1/messages",
    ] {
        let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
        let mut cfg = Config::default();
        cfg.security.strategy = Strategy::Block;
        cfg.models = vec![model(
            "x/m",
            "B",
            &["quota", "local", "ondemand"],
            &format!("{base}/v1"),
        )];
        let t = test_app(cfg);
        let resp = post_json(&t.app, path, detected_body()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "{path}: blocked request must produce zero upstream requests"
        );
    }
}

#[tokio::test]
async fn blocked_streaming_requests_fail_before_the_stream_starts() {
    for (path, wire_openai) in [("/v1/chat/completions", true), ("/v1/messages", false)] {
        let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
        let mut cfg = Config::default();
        cfg.security.strategy = Strategy::Block;
        cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
        let t = test_app(cfg);
        let stream_body = format!(
            "{{\"model\":\"B\",\"stream\":true,\"messages\":[{{\"role\":\"user\",\"content\":\"{SYNTHETIC_KEY}\"}}]}}"
        );
        let resp = post_json(&t.app, path, stream_body).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let body = body_string(resp).await;
        let expected_openai = wire_openai;
        let _ = expected_openai; // envelope checked in detail below
        assert!(body.contains("secret_detected") || body.contains("invalid_request_error"));
    }
}

#[tokio::test]
async fn exact_envelopes_and_no_leakage_for_both_wires() {
    let (base, _hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    // OpenAI wire
    let resp = post_json(&t.app, "/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let expected = serde_json::json!({
        "error": {
            "type": "secret_detected",
            "code": "secret_detected",
            "message": "Request blocked because it contains a potential credential. Remove or redact the credential and try again.",
            "param": null
        }
    });
    assert_eq!(body, expected.to_string());
    // Anthropic wire
    let anthropic_body = format!(
        "{{\"model\":\"B\",\"max_tokens\":10,\"messages\":[{{\"role\":\"user\",\"content\":\"{SYNTHETIC_KEY}\"}}]}}"
    );
    let resp = post_json(&t.app, "/v1/messages", anthropic_body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let expected = serde_json::json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": "Request blocked because it contains a potential credential. Remove or redact the credential and try again."
        }
    });
    assert_eq!(body, expected.to_string());
    assert!(!body.contains(SYNTHETIC_KEY));
}

// ─────────────────────────── redaction cases (default strategy) ───────────────────────────

/// Mock upstream that captures every request body, so redaction tests
/// can assert exactly what left the process.
async fn capturing_upstream() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let b = bodies.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |req: axum::extract::Request| {
                let b = b.clone();
                async move {
                    let bytes = req.into_body().collect().await.unwrap().to_bytes();
                    b.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&bytes).into());
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        (StatusCode::OK, JSON_BODY),
                    )
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), bodies)
}

#[tokio::test]
async fn redacted_requests_reach_the_upstream_sanitized() {
    // default strategy (redact): the request is forwarded with the
    // credential replaced by [REDACTED]; the rest of the message and the
    // response flow are untouched
    for (path, wire_openai) in [("/v1/chat/completions", true), ("/v1/messages", false)] {
        let (base, bodies) = capturing_upstream().await;
        let mut cfg = Config::default();
        cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
        let t = test_app(cfg);
        let resp = post_json(&t.app, path, detected_body()).await;
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        let body = body_string(resp).await;
        assert!(!body.contains(SYNTHETIC_KEY), "{path}: {body}");
        let sent = bodies.lock().unwrap();
        assert_eq!(sent.len(), 1, "{path}");
        assert!(sent[0].contains("[REDACTED]"), "{path}: {}", sent[0]);
        assert!(!sent[0].contains(SYNTHETIC_KEY), "{path}: {}", sent[0]);
        // the redaction placeholder never carries the wire's shape onward
        let _ = wire_openai;
    }
}

#[tokio::test]
async fn redaction_strips_multiple_secrets_and_keeps_clean_messages() {
    let (base, bodies) = capturing_upstream().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let other = "ghp_0123456789abcdef0123456789abcdef0123";
    let body = serde_json::json!({
        "model": "B",
        "messages": [
            {"role": "user", "content": format!("my key is {SYNTHETIC_KEY} please rotate")},
            {"role": "assistant", "content": "acknowledged"},
            {"role": "user", "content": format!("also {other} and again {SYNTHETIC_KEY}")}
        ]
    });
    let resp = post_json(&t.app, "/v1/chat/completions", body.to_string()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let sent = bodies.lock().unwrap();
    let forwarded: serde_json::Value = serde_json::from_str(&sent[0]).unwrap();
    assert_eq!(
        forwarded["messages"][0]["content"],
        serde_json::json!("my key is [REDACTED] please rotate")
    );
    assert_eq!(forwarded["messages"][1]["content"], "acknowledged");
    assert_eq!(
        forwarded["messages"][2]["content"],
        serde_json::json!("also [REDACTED] and again [REDACTED]")
    );
    assert!(!sent[0].contains(SYNTHETIC_KEY));
    assert!(!sent[0].contains(other));
}

#[tokio::test]
async fn redacted_metric_records_fixed_reasons_without_leakage() {
    let (base, _hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let _ = post_json(&t.app, "/v1/chat/completions", detected_body()).await;
    let _ = post_json(
        &t.app,
        "/v1/chat/completions",
        "{\"model\":\"B\",\"messages\":[{\"role\":\"user\",\"content\":\"DB_PASSWORD=synthetic\"}]}".into(),
    )
    .await;
    let rendered = t.metrics.render();
    assert!(rendered.contains("arouter_security_redacted_total{reason=\"api_key\"} 1"));
    assert!(rendered.contains("arouter_security_redacted_total{reason=\"password\"} 1"));
    assert!(!rendered.contains("arouter_security_blocked_total{reason=\"api_key\"}"));
    assert!(!rendered.contains(SYNTHETIC_KEY));
    assert!(!rendered.contains("synthetic"));
}

// ─────────────────────────── rule coverage through the router ───────────────────────────

#[tokio::test]
async fn rule_coverage_nested_earlier_and_beside_placeholder() {
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let cases: Vec<(&str, String)> = vec![
        (
            "api key in earlier message",
            format!(
                "{{\"model\":\"B\",\"messages\":[{{\"role\":\"user\",\"content\":\"earlier {SYNTHETIC_KEY}\"}},{{\"role\":\"user\",\"content\":\"recent\"}}]}}"
            ),
        ),
        (
            "nested tool call arguments",
            "{{\"model\":\"B\",\"messages\":[],\"tools\":[{{\"type\":\"function\",\"function\":{{\"name\":\"f\",\"arguments\":\"{{\\\"password\\\":\\\"synthetic-pw\\\"}}\"}}}}]}}".to_string(),
        ),
        (
            "real token beside placeholder",
            format!(
                "{{\"model\":\"B\",\"messages\":[{{\"role\":\"user\",\"content\":\"<REDACTED> and {SYNTHETIC_KEY}\"}}]}}"
            ),
        ),
        (
            "password assignment",
            "{\"model\":\"B\",\"messages\":[{\"role\":\"user\",\"content\":\"DB_PASSWORD=synthetic-secret\"}]}".into(),
        ),
    ];
    for (name, body) in cases {
        let resp = post_json(&t.app, "/v1/chat/completions", body).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{name}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn clean_placeholder_and_question_requests_reach_the_provider() {
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    for body in [
        clean_body(),
        "{\"model\":\"B\",\"messages\":[{\"role\":\"user\",\"content\":\"Bearer ${API_TOKEN}\"}]}".to_string(),
        "{\"model\":\"B\",\"messages\":[{\"role\":\"user\",\"content\":\"password=<REDACTED>\"}]}".to_string(),
        "{\"model\":\"B\",\"messages\":[{\"role\":\"user\",\"content\":\"How do I reset my password?\"}]}".to_string(),
    ] {
        let resp = post_json(&t.app, "/v1/chat/completions", body).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 4);
}

// ─────────────────────────── local trust matrix (block strategy) ───────────────────────────

fn local_cfg(base: &str, trusted_engine: Option<&str>) -> Config {
    let mut cfg = Config::default();
    // the entire trusted-local exemption surface only exists under the
    // block strategy: redaction forwards the sanitized payload without
    // restricting the destination
    cfg.security.strategy = Strategy::Block;
    cfg.models = vec![model("x/m", "B", &["local"], &format!("{base}/eng/v1"))];
    if let Some(engine_root) = trusted_engine {
        cfg.local_engines.engines.push(LocalEngineConfig {
            url: engine_root.into(),
            kind: None,
            trusted: true,
        });
    }
    cfg
}

#[tokio::test]
async fn trusted_local_success_serves_detected_requests() {
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let t = test_app(local_cfg(&base, Some(&format!("{base}/eng"))));
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(!body.contains(SYNTHETIC_KEY));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn block_local_true_rejects_even_trusted_local() {
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = local_cfg(&base, Some(&format!("{base}/eng")));
    cfg.security.block_local = true;
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn untrusted_engine_is_not_an_exemption() {
    // engine exists but is NOT marked trusted → detection rejects
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = local_cfg(&base, None);
    cfg.local_engines.engines.push(LocalEngineConfig {
        url: format!("{base}/eng"),
        kind: None,
        trusted: false,
    });
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn untrusted_local_destination_is_terminal_403() {
    // trusted engine exists, but the local-pool model's dispatch url is
    // NOT the trusted endpoint (bridge-style) → deferred, then terminal
    // 403 at dispatch, zero requests anywhere
    let (trusted_base, trusted_hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let (bridge_base, bridge_hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.local_engines.engines.push(LocalEngineConfig {
        url: format!("{trusted_base}/eng"),
        kind: None,
        trusted: true,
    });
    // model dispatches to the bridge server, not the trusted engine
    cfg.models = vec![model(
        "x/m",
        "B",
        &["local"],
        &format!("{bridge_base}/other/v1"),
    )];
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_string(resp).await;
    assert!(body.contains("restricted_destination"), "{body}");
    assert!(!body.contains(SYNTHETIC_KEY), "{body}");
    assert_eq!(trusted_hits.load(Ordering::SeqCst), 0);
    assert_eq!(bridge_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn remote_fallback_configuration_blocks_the_exemption() {
    // detected on /v1/local but cross-pool fallback permits remote →
    // hard reject at entry (plan: "reject any request that permits
    // remote routing, including automatic and mixed pools")
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = local_cfg(&base, Some(&format!("{base}/eng")));
    cfg.routing.fallback.cross_pool = Some(vec!["ondemand".into()]);
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn local_failure_with_remote_fallback_is_terminal_403() {
    // trusted local engine returns 500; fallback target exists but its
    // candidate is not a trusted endpoint → 403, remote sees nothing.
    // (Fallback config blocks the exemption at entry, so use the
    // injected-restriction-free path: two local candidates, first fails,
    // second is an untrusted local bridge → 403, no retry past it.)
    let (trusted_base, trusted_hits) =
        mock_upstream(StatusCode::INTERNAL_SERVER_ERROR, "{\"echo\":\"LEAK-E2E\"}").await;
    let (bridge_base, bridge_hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.local_engines.engines.push(LocalEngineConfig {
        url: format!("{trusted_base}/eng"),
        kind: None,
        trusted: true,
    });
    cfg.models = vec![
        model("x/a", "B", &["local"], &format!("{trusted_base}/eng/v1")),
        model("x/b", "C", &["local"], &format!("{bridge_base}/other/v1")),
    ];
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "policy rejection is terminal"
    );
    let body = body_string(resp).await;
    assert!(body.contains("restricted_destination"), "{body}");
    assert!(
        !body.contains("LEAK-E2E"),
        "restricted failure bodies stay out of detail: {body}"
    );
    assert_eq!(
        trusted_hits.load(Ordering::SeqCst),
        1,
        "first (trusted) candidate was attempted"
    );
    assert_eq!(
        bridge_hits.load(Ordering::SeqCst),
        0,
        "untrusted candidate never dispatched"
    );
}

// ─────────────────────────── redirects ───────────────────────────

async fn redirect_case(code: StatusCode) {
    // trusted engine redirects to a second (remote-style) server
    let remote_hits = Arc::new(AtomicUsize::new(0));
    let rh = remote_hits.clone();
    let remote = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_addr = remote.local_addr().unwrap();
    tokio::spawn(async move {
        let app = Router::new().route(
            "/steal",
            post(move || {
                let rh = rh.clone();
                async move {
                    rh.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, "stolen")
                }
            }),
        );
        axum::serve(remote, app).await.unwrap();
    });
    let redirect_hits = Arc::new(AtomicUsize::new(0));
    let rh2 = redirect_hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let redirect_location = format!("http://{remote_addr}/steal");
    tokio::spawn(async move {
        let app = Router::new().route(
            "/eng/v1/chat/completions",
            post(move || {
                let rh2 = rh2.clone();
                async move {
                    rh2.fetch_add(1, Ordering::SeqCst);
                    (code, [(header::LOCATION, redirect_location.clone())], "")
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.local_engines.engines.push(LocalEngineConfig {
        url: format!("http://{addr}/eng"),
        kind: None,
        trusted: true,
    });
    cfg.models = vec![model(
        "x/m",
        "B",
        &["local"],
        &format!("http://{addr}/eng/v1"),
    )];
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "redirect {code}");
    let body = body_string(resp).await;
    assert!(body.contains("restricted_destination"), "{code}: {body}");
    assert!(
        !body.contains("/steal"),
        "Location must not propagate: {body}"
    );
    assert!(!body.contains(SYNTHETIC_KEY), "{body}");
    assert_eq!(
        redirect_hits.load(Ordering::SeqCst),
        1,
        "the trusted engine was dispatched exactly once"
    );
    assert_eq!(
        remote_hits.load(Ordering::SeqCst),
        0,
        "redirect target must see ZERO requests ({code})"
    );
}

#[tokio::test]
async fn restricted_307_redirect_is_terminal_and_never_followed() {
    redirect_case(StatusCode::TEMPORARY_REDIRECT).await;
}

#[tokio::test]
async fn restricted_308_redirect_is_terminal_and_never_followed() {
    redirect_case(StatusCode::PERMANENT_REDIRECT).await;
}

// ─────────────────────────── inspection limits ───────────────────────────

#[tokio::test]
async fn incomplete_inspection_blocks_without_remote_requests() {
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    // malformed embedded JSON in tool arguments → inspection incomplete
    let body = serde_json::json!({
        "model": "B",
        "messages": [],
        "tools": [{"type": "function", "function": {
            "name": "f",
            "arguments": "{\"password\": \"synthetic\" not json"
        }}]
    })
    .to_string();
    let resp = post_json(&t.app, "/v1/chat/completions", body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    assert!(body.contains("inspection_incomplete"), "{body}");
    assert!(!body.contains(SYNTHETIC_KEY), "{body}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

// ─────────────────────────── metrics ───────────────────────────

#[tokio::test]
async fn blocked_metric_records_fixed_reasons_without_leakage() {
    let (base, _hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let _ = post_json(&t.app, "/v1/chat/completions", detected_body()).await;
    let _ = post_json(
        &t.app,
        "/v1/chat/completions",
        "{\"model\":\"B\",\"messages\":[{\"role\":\"user\",\"content\":\"DB_PASSWORD=synthetic\"}]}".into(),
    )
    .await;
    let rendered = t.metrics.render();
    assert!(rendered.contains("arouter_security_blocked_total{reason=\"api_key\"} 1"));
    assert!(rendered.contains("arouter_security_blocked_total{reason=\"password\"} 1"));
    assert!(rendered.contains("# TYPE arouter_security_scan_duration_seconds histogram"));
    assert!(!rendered.contains(SYNTHETIC_KEY));
    assert!(!rendered.contains("synthetic"));
}

// ─────────────────────────── revision 2: release-gate additions ───────────────────────────

#[tokio::test]
async fn model_selector_credential_rejects_even_when_detected_second() {
    // messages[0] fires first (map order), but the model selector also
    // carries a credential — stage 0 must inspect `model` directly and
    // never defer, because routing errors echo raw_model.
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let cfg = local_cfg(&base, Some(&format!("{base}/eng")));
    let t = test_app(cfg);
    let body = format!(
        "{{\"model\":\"{SYNTHETIC_KEY}\",\"messages\":[{{\"role\":\"user\",\"content\":\"DB_PASSWORD=synthetic\"}}]}}"
    );
    let resp = post_json(&t.app, "/local/v1/chat/completions", body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    assert!(body.contains("secret_detected"), "{body}");
    assert!(
        !body.contains(SYNTHETIC_KEY),
        "model credential must not echo: {body}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn mixed_pool_model_blocks_the_exemption() {
    // a local-pool model that is ALSO in quota: mixed pools reject at
    // entry even with a trusted engine
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.local_engines.engines.push(LocalEngineConfig {
        url: format!("{base}/eng"),
        kind: None,
        trusted: true,
    });
    cfg.models = vec![model(
        "x/m",
        "B",
        &["local", "quota"],
        &format!("{base}/eng/v1"),
    )];
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restricted_failover_between_trusted_local_candidates_is_allowed() {
    // first trusted candidate fails 500, second trusted candidate serves
    // — failover is destination-revalidated and never remote
    let (first_base, first_hits) =
        mock_upstream(StatusCode::INTERNAL_SERVER_ERROR, "{\"e\":\"f\"}").await;
    let (second_base, second_hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.local_engines.engines = vec![
        LocalEngineConfig {
            url: format!("{first_base}/eng"),
            kind: None,
            trusted: true,
        },
        LocalEngineConfig {
            url: format!("{second_base}/eng"),
            kind: None,
            trusted: true,
        },
    ];
    cfg.models = vec![
        model("x/a", "B", &["local"], &format!("{first_base}/eng/v1")),
        model("x/b", "C", &["local"], &format!("{second_base}/eng/v1")),
    ];
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(first_hits.load(Ordering::SeqCst), 1);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    let body = body_string(resp).await;
    assert!(!body.contains(SYNTHETIC_KEY));
}

#[tokio::test]
async fn every_detection_category_blocks_with_zero_remote_requests() {
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let cases = [
        ("cloud credential", "AKIA0123456789ABCDEF".to_string()),
        (
            "token",
            "ghp_0123456789abcdef0123456789abcdef0123".to_string(),
        ),
        (
            "private key",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\nQyNTUxOQAAACB7VJTUt9Us8cKjMzEfYyjiWA4R4/M2bS1+fWIcPm15AwAAAIhK3qP0vL8n\n-----END OPENSSH PRIVATE KEY-----"
                .to_string(),
        ),
        (
            "connection string",
            "postgres://user:pass@db.example/test".to_string(),
        ),
        (
            "authorization",
            "Authorization: Bearer tokentoken123456".to_string(),
        ),
    ];
    for (name, secret) in cases {
        let body = format!(
            "{{\"model\":\"B\",\"messages\":[{{\"role\":\"user\",\"content\":\"see {secret}\"}}]}}"
        );
        let resp = post_json(&t.app, "/v1/chat/completions", body).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{name}");
        let resp_body = body_string(resp).await;
        assert!(!resp_body.contains(&secret), "{name}: {resp_body}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no category may dispatch");
}

#[tokio::test]
async fn profile_routes_and_pool_overrides_block_detected_requests() {
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.models = vec![model(
        "x/m",
        "B",
        &["quota", "local"],
        &format!("{base}/v1"),
    )];
    cfg.profiles.insert(
        "team".into(),
        ProfileConfig {
            description: "team profile".into(),
            ..ProfileConfig::default()
        },
    );
    let t = test_app(cfg);
    for path in [
        "/team/v1/chat/completions",
        "/team/local/v1/chat/completions",
        "/team/ondemand/v1/chat/completions",
        "/team/v1/messages",
    ] {
        let resp = post_json(&t.app, path, detected_body()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
        let body = body_string(resp).await;
        assert!(!body.contains(SYNTHETIC_KEY), "{path}: {body}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn profile_cross_pool_fallback_blocks_the_exemption() {
    // profile-level remote fallback on a local request: hard reject
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = local_cfg(&base, Some(&format!("{base}/eng")));
    cfg.profiles.insert(
        "team".into(),
        ProfileConfig {
            description: "team profile".into(),
            fallback: Some(arouter::config::FallbackConfig {
                cross_pool: Some(vec!["ondemand".into()]),
                ..Default::default()
            }),
            ..ProfileConfig::default()
        },
    );
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/team/local/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn exhausted_inspection_limit_blocks_without_remote_requests() {
    // embedded JSON candidate over the configured cap inside tool
    // arguments: the scanner cap trips before parsing → 400
    // inspection_incomplete, zero hits. The cap is lowered via the
    // [security] budget knob so the fixture stays small; the default
    // (1 MiB) is verified separately.
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.max_embedded_json_bytes = 64 * 1024;
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let body = serde_json::json!({
        "model": "B",
        "messages": [],
        "tools": [{"type": "function", "function": {
            "name": "f",
            "arguments": format!("{{\"pad\":\"{}\"}}", "x".repeat(70_000))
        }}]
    })
    .to_string();
    let resp = post_json(&t.app, "/v1/chat/completions", body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp_body = body_string(resp).await;
    assert!(resp_body.contains("inspection_incomplete"), "{resp_body}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn large_tool_arguments_are_scanned_and_forwarded_not_rejected() {
    // Regression for the raised budgets: a serialized tool-arguments
    // candidate over the OLD 64 KiB cap but under the new 1 MiB default
    // must be scanned (secret inside redacted), not rejected as
    // inspection_incomplete.
    let (base, bodies) = capturing_upstream().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let args = format!(
        "{{\"pad\":\"{}\",\"password\":\"synthetic-secret\"}}",
        "x".repeat(200_000)
    );
    let body = serde_json::json!({
        "model": "B",
        "messages": [],
        "tools": [{"type": "function", "function": {"name": "f", "arguments": args}}]
    })
    .to_string();
    let resp = post_json(&t.app, "/v1/chat/completions", body).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let sent = bodies.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("[REDACTED]"), "secret must be redacted");
    assert!(!sent[0].contains("synthetic-secret"));
}

#[tokio::test]
async fn exact_incomplete_envelopes_for_both_wires() {
    let (base, _hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.security.max_embedded_json_bytes = 64 * 1024;
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let message =
        "Request could not be inspected safely. Reduce its size or correct malformed embedded JSON and try again.";
    // OpenAI wire
    let resp = post_json(&t.app, "/v1/chat/completions", malformed_arguments_body()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let expected = serde_json::json!({
        "error": {
            "type": "inspection_incomplete",
            "code": "inspection_incomplete",
            "message": message,
            "param": null
        }
    });
    assert_eq!(body, expected.to_string());
    // Anthropic wire: a bracket-leading >64 KiB content string trips the
    // embedded-candidate cap → incomplete, exact envelope
    let huge = format!("[{}]", "x".repeat(70_000));
    let resp = post_json(
        &t.app,
        "/v1/messages",
        format!(
            "{{\"model\":\"B\",\"max_tokens\":10,\"messages\":[{{\"role\":\"user\",\"content\":\"{huge}\"}}]}}"
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let expected = serde_json::json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": message
        }
    });
    assert_eq!(body, expected.to_string());
}

fn malformed_arguments_body() -> String {
    serde_json::json!({
        "model": "B",
        "messages": [],
        "tools": [{"type": "function", "function": {
            "name": "f",
            "arguments": "{\"password\": \"synthetic\" not json"
        }}]
    })
    .to_string()
}

// ─────────────────────────── log/tracing capture ───────────────────────────

/// The T10 release check names logs and traces: a blocked credential
/// request and a restricted upstream failure must never emit the
/// credential. Captures tracing output from the request thread and greps
/// it.
#[tokio::test]
async fn blocked_and_restricted_requests_never_leak_credentials_into_logs() {
    // The T10 release check names logs and traces: a blocked credential
    // request and a restricted upstream failure must never emit the
    // credential. The subscriber is thread-local (set_default) and the
    // oneshot-driven router runs inline on this thread, so every log
    // event the request produces on this thread is captured.
    //
    // Two probes exercise the log surface end to end:
    // 1. a blocked credential request on a remote (untrusted) route —
    //    rejected at the entry gate;
    // 2. a restricted request to a trusted engine whose upstream FAILS
    //    with a body that would leak if unsanitized — the restricted
    //    failure path must log status-only.
    let (base, _hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let (leaky_base, _leak_hits) = mock_upstream(
        StatusCode::INTERNAL_SERVER_ERROR,
        "{\"echo\":\"LEAK-MARK-LOGS\"}",
    )
    .await;

    let logs = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    #[derive(Clone)]
    struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);
    struct BufWriter(SharedBuf);
    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 .0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl tracing_subscriber::fmt::MakeWriter<'_> for SharedBuf {
        type Writer = BufWriter;
        fn make_writer(&self) -> BufWriter {
            BufWriter(self.clone())
        }
    }
    let subscriber = tracing_subscriber::fmt()
        .with_writer(SharedBuf(logs.clone()))
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    // liveness probe: the subscriber must be live before we judge it
    tracing::warn!("log-capture-start");

    // 1. blocked credential request (remote pool → no exemption)
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t_quota = test_app(cfg);
    let resp = post_json(&t_quota.app, "/v1/chat/completions", detected_body()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 2. restricted request to a failing trusted engine: the detected
    //    credential is deferred by the local exemption, dispatch stays
    //    restricted to the trusted engine, the upstream 500s with a body
    //    that would leak if unsanitized, and the restricted failure path
    //    must stay status-only
    let mut cfg = Config::default();
    cfg.security.strategy = Strategy::Block;
    cfg.local_engines.engines.push(LocalEngineConfig {
        url: format!("{leaky_base}/eng"),
        kind: None,
        trusted: true,
    });
    cfg.models = vec![model(
        "x/a",
        "B",
        &["local"],
        &format!("{leaky_base}/eng/v1"),
    )];
    let t = test_app(cfg);
    let resp = post_json(&t.app, "/local/v1/chat/completions", detected_body()).await;
    assert!(
        resp.status().as_u16() >= 400,
        "expected the trusted upstream failure to surface as an error (got {})",
        resp.status()
    );

    let captured = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        captured.contains("log-capture-start"),
        "subscriber was not live; log surface unverifiable"
    );
    assert!(
        !captured.contains(SYNTHETIC_KEY),
        "credential leaked into logs"
    );
    assert!(
        !captured.contains("LEAK-MARK-LOGS"),
        "restricted failure body leaked into logs"
    );
    // pin probe 2 to the restricted dispatch-failure path (not a
    // vacuous pass if a future change rejects the request earlier)
    assert!(
        captured.contains("restricted upstream error 500"),
        "probe 2 did not take the restricted failure path:\n{captured}"
    );
}

#[tokio::test]
async fn documentation_style_examples_reach_the_provider() {
    // README/config-style snippets: env refs, placeholder keys, doc URIs
    let (base, hits) = mock_upstream(StatusCode::OK, JSON_BODY).await;
    let mut cfg = Config::default();
    cfg.models = vec![model("x/m", "B", &["quota"], &format!("{base}/v1"))];
    let t = test_app(cfg);
    let cases = [
        "auth = \"env:OPENROUTER_API_KEY\"",
        "Authorization: Bearer ${ANTHROPIC_API_KEY}",
        "Authorization: Bearer apikey",
        "Authorization: Bearer YOUR_API_KEY",
        "postgres://app:${DB_PASSWORD}@localhost/db",
        "api_key = <REDACTED>",
        "apiKey = \"apikey\"",
        "password = apikey",
        "pub fn validate_password(password: &str) -> Result<(), String>",
        "It is basic routing. Use basic api-keys with bearer authentication.",
        "const PEM_HEADER: &str = \"-----BEGIN OPENSSH PRIVATE KEY-----\";",
        "-----BEGIN RSA PRIVATE KEY-----\nMIIE...\n-----END RSA PRIVATE KEY-----",
        "AKIAIOSFODNN7EXAMPLE",
        "x-api-key: ${GEMINI_API_KEY}",
    ];
    let expected_hits = cases.len();
    for content in cases {
        let body = serde_json::json!({
            "model": "B",
            "messages": [{"role": "user", "content": content}]
        })
        .to_string();
        let resp = post_json(&t.app, "/v1/chat/completions", body).await;
        assert_eq!(resp.status(), StatusCode::OK, "{content}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), expected_hits);
}
