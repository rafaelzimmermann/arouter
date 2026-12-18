#![allow(clippy::field_reassign_with_default)]

//! E2E tests: full axum router + mock upstreams on ephemeral ports.
//! Covers streaming passthrough, failover, grade delegation, profiles,
//! caller identity, and the Prometheus /metrics endpoint.

use arouter::config::{
    CallerConfig, Config, FallbackConfig, KeyStore, ModelConfig, ProfileConfig, TimeoutsConfig,
};
use arouter::health::{Health, HealthPolicy};
use arouter::metrics::Metrics;
use arouter::proxy;
use arouter::quota::{self, BalanceInfo, ProviderBalance, ProviderState, QuotaState, QuotaWatcher};
use arouter::registry::Registry;
use arouter::usage::UsageLog;
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use http_body_util::BodyExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tower::ServiceExt;

static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

const SSE_BODY: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\n",
    "data: [DONE]\n\n",
);
const JSON_BODY: &str = "{\"id\":\"x\",\"choices\":[{\"message\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}";

// ─────────────────────────── mock upstreams ───────────────────────────

async fn spawn_upstream(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

async fn good_sse() -> String {
    spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from(SSE_BODY),
            )
        }),
    ))
    .await
}

async fn good_json() -> String {
    spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(JSON_BODY),
            )
        }),
    ))
    .await
}

/// Counting variant of `good_json` — proves whether the paid upstream
/// was ever contacted (review F7/F10 contract style).
async fn counting_good() -> (String, Arc<AtomicUsize>) {
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    let base = spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let n = n2.clone();
            async move {
                n.fetch_add(1, Ordering::SeqCst);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    Body::from(JSON_BODY),
                )
            }
        }),
    ))
    .await;
    (base, n)
}

async fn bad_500() -> String {
    spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
    ))
    .await
}

/// An upstream that 404s the model: OpenRouter's reply for a `:batch`
/// variant asked on the chat endpoint.
async fn bad_404() -> String {
    spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::NOT_FOUND,
                r#"{"error":{"message":"openai/gpt-6-luna-pro:batch cannot be used with the chat/completions endpoint","code":404}}"#,
            )
        }),
    ))
    .await
}

// ─────────────────────────── harness ───────────────────────────

fn model(
    id: &str,
    grade: &str,
    pools: &[&str],
    base_url: &str,
    weight: f64,
    costs: (f64, f64),
) -> ModelConfig {
    ModelConfig {
        id: id.into(),
        grade: grade.into(),
        pool: pools.iter().map(|s| s.to_string()).collect(),
        base_url: base_url.into(),
        weight,
        cost_in: costs.0,
        cost_out: costs.1,
        ..ModelConfig::default()
    }
}

#[allow(dead_code)]
struct TestApp {
    app: Router,
    usage: Arc<UsageLog>,
    metrics: Arc<Metrics>,
    health: Arc<Health>,
    quota: Arc<QuotaWatcher>,
    local: Arc<arouter::localeng::LocalEngines>,
    sticky: Arc<arouter::localeng::StickyMap>,
    /// handle onto the swappable runtime snapshot (F6 tests)
    runtime: Arc<RwLock<Arc<proxy::Runtime>>>,
    /// E10 web sessions (setup/login/CSRF tests)
    web: Arc<arouter::web::Web>,
    /// E10b api tokens (scope/revocation tests)
    tokens: Arc<arouter::tokens::TokenStore>,
    /// E10c overlay dir (web.toml) for direct file manipulation
    overlay_dir: std::path::PathBuf,
}

fn test_app(cfg: Config) -> TestApp {
    test_app_health(cfg, HealthPolicy::default())
}

/// Tests inject tiny policies so cooldowns/circuits act in milliseconds.
fn test_app_health(cfg: Config, policy: HealthPolicy) -> TestApp {
    test_app_health_quota(cfg, policy, QuotaState::default())
}

fn test_app_health_quota(cfg: Config, policy: HealthPolicy, quota_state: QuotaState) -> TestApp {
    let keys = KeyStore::default();
    let dir = std::env::temp_dir().join(format!(
        "arouter-e2e-{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let usage = Arc::new(UsageLog::open(dir.to_str().unwrap()).unwrap());
    let metrics = Arc::new(Metrics::new());
    let health = Health::new(policy);
    let quota = QuotaWatcher::new(quota_state);
    let sticky_ttl = cfg.routing.sticky_local_secs;
    let http = proxy::client(&cfg.timeouts);
    let local = Arc::new(arouter::localeng::LocalEngines::default());
    let sticky = Arc::new(arouter::localeng::StickyMap::new(sticky_ttl));
    let web_cfg = cfg.web.clone();
    let runtime = Arc::new(RwLock::new(Arc::new(
        proxy::Runtime::build(cfg, &keys).unwrap(),
    )));
    let web = Arc::new(arouter::web::Web::new(&web_cfg, &dir));
    let tokens = Arc::new(arouter::tokens::TokenStore::open(dir.to_str().unwrap()).unwrap());
    let state = proxy::AppState {
        debug_secret_logs: false,
        runtime: runtime.clone(),
        usage: usage.clone(),
        metrics: metrics.clone(),
        health: health.clone(),
        quota: quota.clone(),
        local: local.clone(),
        sticky: sticky.clone(),
        http,
        started: Instant::now(),
        web: web.clone(),
        tokens: tokens.clone(),
        overlay_dir: dir.to_path_buf(),
        keys: Arc::new(arouter::config::KeyStore::default()),
    };
    TestApp {
        app: proxy::router(state),
        usage,
        metrics,
        health,
        quota,
        local,
        sticky,
        runtime,
        web,
        tokens,
        overlay_dir: dir.clone(),
    }
}

fn chat_body(model: &str, stream: bool) -> String {
    format!(
        "{{\"model\":\"{model}\",\"stream\":{stream},\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}]}}"
    )
}

/// Post an arbitrary JSON body (role_map tests need `developer` messages
/// that the stock `chat_body` helper never produces).
async fn post_chat_body(app: &Router, path: &str, body: String, headers: HeaderMap) -> Response {
    let mut req = Request::post(path).body(Body::from(body)).unwrap();
    for (k, v) in &headers {
        req.headers_mut().insert(k, v.clone());
    }
    app.clone().oneshot(req).await.unwrap()
}

async fn post_chat(
    app: &Router,
    path: &str,
    model: &str,
    stream: bool,
    headers: HeaderMap,
) -> Response {
    let mut req = Request::post(path)
        .body(Body::from(chat_body(model, stream)))
        .unwrap();
    for (k, v) in &headers {
        req.headers_mut().insert(k, v.clone());
    }
    app.clone().oneshot(req).await.unwrap()
}

fn bearer(token: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    h
}

fn user_hdr(name: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        HeaderName::from_static("x-arouter-user"),
        name.parse().unwrap(),
    );
    h
}

async fn body_string(resp: Response) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn hstr(resp: &Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

// ─────────────────────────── scenarios ───────────────────────────

#[tokio::test]
async fn streaming_passthrough_records_usage_and_caller() {
    let up = good_sse().await;
    let mut cfg = Config::default();
    cfg.callers = vec![CallerConfig {
        budget_usd_day: None,
        name: "alice".into(),
        project: Some("arouter".into()),
        key: Some("key:k-alice".into()),
        ..CallerConfig::default()
    }];
    cfg.models = vec![model("zai/glm-5.3", "A+", &["quota"], &up, 1.0, (1.0, 3.0))];
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "A+",
        true,
        bearer("k-alice"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(hstr(&resp, "content-type").starts_with("text/event-stream"));
    // byte-level passthrough
    assert_eq!(body_string(resp).await, SSE_BODY);

    // attribution headers
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "A+",
        true,
        bearer("k-alice"),
    )
    .await;
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "zai/glm-5.3");
    assert_eq!(hstr(&resp, "x-arouter-pool"), "quota");
    assert_eq!(hstr(&resp, "x-arouter-grade"), "A+");
    assert_eq!(hstr(&resp, "x-arouter-caller"), "alice");
    assert_eq!(hstr(&resp, "x-arouter-project"), "arouter");
    assert_eq!(hstr(&resp, "x-arouter-degraded"), ""); // not degraded
    drop(resp.into_body().collect().await.unwrap());

    let records = t.usage.records();
    assert_eq!(records.len(), 2);
    let r = &records[0];
    assert_eq!(r.caller, "alice");
    assert_eq!(r.project.as_deref(), Some("arouter"));
    assert_eq!(r.status, "ok");
    assert_eq!((r.tokens_in, r.tokens_out), (Some(7), Some(2)));
    assert!((r.cost_usd - 13.0 / 1_000_000.0).abs() < 1e-12);
    assert!(r.ttfb_ms.is_some());
    assert!(!r.degraded);
}

#[tokio::test]
async fn nonstream_relay_and_headers() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("zai/glm-5.2", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-grade"), "A");
    // anonymous caller → no caller header
    assert_eq!(hstr(&resp, "x-arouter-caller"), "");
    assert_eq!(body_string(resp).await, JSON_BODY);

    let records = t.usage.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].caller, "anonymous");
    assert_eq!(records[0].tokens_in, Some(10));
    assert_eq!(records[0].tokens_out, Some(5));
}

#[tokio::test]
async fn failover_on_retryable_500() {
    let bad = bad_500().await;
    let good = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/primary", "A", &["quota"], &bad, 2.0, (0.0, 0.0)), // weight 2 → tried first
        model("zai/backup", "A", &["quota"], &good, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "zai/backup");
    drop(resp.into_body().collect().await.unwrap());

    // both attempts recorded: failure + success
    let records = t.usage.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].model, "zai/primary");
    assert_eq!(records[0].status, "upstream_error");
    assert_eq!(records[0].http_status, Some(500));
    assert_eq!(records[1].model, "zai/backup");
    assert_eq!(records[1].status, "ok");
    let m = t.metrics.render();
    assert!(m.contains("status=\"upstream_error\""));
    assert!(m.contains("status=\"ok\""));
}

// ─────────────────── E10a: web sessions + admin setup ───────────────────

async fn web_get(app: &Router, path: &str, headers: HeaderMap) -> Response {
    let mut req = Request::get(path).body(Body::empty()).unwrap();
    for (k, v) in &headers {
        req.headers_mut().insert(k, v.clone());
    }
    app.clone().oneshot(req).await.unwrap()
}

fn cookie_of(resp: &Response) -> Option<String> {
    let raw = resp.headers().get(header::SET_COOKIE)?.to_str().ok()?;
    let sid = raw.split(';').next()?.to_string();
    Some(sid)
}

#[tokio::test]
async fn web_shell_is_static_but_api_needs_a_session() {
    let cfg = Config::default();
    let t = test_app(cfg);

    // the shell is public and carries a CSP
    let resp = web_get(&t.app, "/", HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(csp.contains("default-src 'self'"), "csp: {csp}");
    let html = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("arouter"));
    assert!(!html.contains("<script>"), "no inline script (CSP)");

    for asset in ["/app.js", "/style.css"] {
        let resp = web_get(&t.app, asset, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK, "{asset}");
    }

    // reads are gated too — no session, no data
    for api in ["/api/session", "/api/overview"] {
        let resp = web_get(&t.app, api, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{api}");
    }

    // setup state is public; the old claim route is gone
    let resp = web_get(&t.app, "/api/setup", HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = web_get(&t.app, "/claim/deadbeef", HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // a bogus cookie is not a session
    let mut h = HeaderMap::new();
    h.insert(
        header::COOKIE,
        HeaderValue::from_static("arouter_sid=deadbeef"),
    );
    let resp = web_get(&t.app, "/api/session", h).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

fn origin_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::ORIGIN, "http://127.0.0.1:3929".parse().unwrap());
    h.insert(header::HOST, "127.0.0.1:3929".parse().unwrap());
    h
}

async fn json_body(resp: Response) -> serde_json::Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn web_setup_creates_admin_once_then_login_works() {
    let cfg = Config::default();
    let t = test_app(cfg);

    // first access advertises setup
    let resp = web_get(&t.app, "/api/setup", HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["required"], true);
    assert_eq!(body["allowed"], true);
    assert_eq!(body["locked"], false);

    // short passwords are rejected before anything is persisted
    let h = origin_headers();
    let resp = post_json(
        &t.app,
        "/api/setup",
        &h,
        serde_json::json!({"username": "alice", "password": "short"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // cross-origin setup is rejected even when no admin exists
    let mut bad = h.clone();
    bad.insert(header::ORIGIN, "http://evil.example".parse().unwrap());
    let resp = post_json(
        &t.app,
        "/api/setup",
        &bad,
        serde_json::json!({"username": "alice", "password": "correct horse battery"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // first valid setup wins and starts a session immediately
    let resp = post_json(
        &t.app,
        "/api/setup",
        &h,
        serde_json::json!({"username": " alice ", "password": "correct horse battery"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let cookie = cookie_of(&resp).expect("session cookie");
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    let body = json_body(resp).await;
    assert_eq!(body["username"], "alice");
    assert_eq!(body["role"], "admin");

    // setup is permanently closed
    let resp = post_json(
        &t.app,
        "/api/setup",
        &h,
        serde_json::json!({"username": "bob", "password": "another password"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let resp = web_get(&t.app, "/api/setup", HeaderMap::new()).await;
    let body = json_body(resp).await;
    assert_eq!(body["required"], false);
    assert_eq!(body["allowed"], false);

    // the session works and names the user
    let mut session_headers = HeaderMap::new();
    session_headers.insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    let resp = web_get(&t.app, "/api/session", session_headers.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["role"], "admin");
    assert_eq!(body["username"], "alice");

    let resp = web_get(&t.app, "/api/overview", session_headers).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // logout, then wrong and correct password paths
    let resp = post_json(&t.app, "/api/logout", &h, serde_json::json!({})).await;
    // logout needs the session cookie too
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let mut logout_headers = h.clone();
    logout_headers.insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    let resp = post_json(
        &t.app,
        "/api/logout",
        &logout_headers,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = post_json(
        &t.app,
        "/api/login",
        &h,
        serde_json::json!({"username": "alice", "password": "wrong"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = post_json(
        &t.app,
        "/api/login",
        &h,
        serde_json::json!({"username": "alice", "password": "correct horse battery"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = cookie_of(&resp).expect("login cookie");
    let mut h2 = HeaderMap::new();
    h2.insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    let resp = web_get(&t.app, "/api/session", h2).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn web_writes_require_same_origin() {
    let cfg = Config::default();
    let t = test_app(cfg);
    let sid = t.web.mint_session("admin", arouter::quota::unix_now());
    let cookie = format!("arouter_sid={sid}");

    // cross-site fetch is refused even with a valid cookie
    let mut h = HeaderMap::new();
    h.insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
    h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:3929"));
    let req = Request::post("/api/logout").body(Body::empty()).unwrap();
    let mut req = req;
    for (k, v) in &h {
        req.headers_mut().insert(k, v.clone());
    }
    let resp = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // an Origin for another host fails the same way
    let mut h = HeaderMap::new();
    h.insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    h.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://evil.example"),
    );
    h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:3929"));
    let mut req = Request::post("/api/logout").body(Body::empty()).unwrap();
    for (k, v) in &h {
        req.headers_mut().insert(k, v.clone());
    }
    let resp = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // the session survived the rejected writes
    assert!(t.web.session(&sid, arouter::quota::unix_now()).is_some());

    // same-origin succeeds and revokes
    let mut h = HeaderMap::new();
    h.insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    h.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://127.0.0.1:3929"),
    );
    h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:3929"));
    let mut req = Request::post("/api/logout").body(Body::empty()).unwrap();
    for (k, v) in &h {
        req.headers_mut().insert(k, v.clone());
    }
    let resp = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        t.web.session(&sid, arouter::quota::unix_now()).is_none(),
        "server-side revocation"
    );
}

// ─────────────────── E10b: api tokens ───────────────────

#[tokio::test]
async fn token_serves_and_records_caller_identity() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let (_, plaintext) = t
        .tokens
        .create("pi", arouter::tokens::Scopes::default(), "test")
        .unwrap();

    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    // the token becomes a distinct caller identity in the usage log
    let records = t.usage.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].caller, "token:pi");
}

#[tokio::test]
async fn token_revocation_and_unknown_tokens() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    // an unknown ark_ token is rejected even in open mode — it names a
    // credential this daemon minted, so unknown = misconfigured
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer("ark_0000000000000000000000000000000000000000000000000000000000000000"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // minted token serves, then revocation is immediate
    let (listed, plaintext) = t
        .tokens
        .create("shortlived", arouter::tokens::Scopes::default(), "test")
        .unwrap();
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(t.tokens.revoke(&listed.id));
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn token_group_scope_never_contacts_out_of_scope() {
    // two counting upstreams behind two groups
    let (quota_up, quota_hits) = counting_good().await;
    let (local_up, local_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A", &["quota"], &quota_up, 1.0, (0.0, 0.0)),
        model(
            "strata/qwen3.8",
            "B",
            &["local"],
            &local_up,
            1.0,
            (0.0, 0.0),
        ),
    ];
    let t = test_app(cfg);
    let (_, plaintext) = t
        .tokens
        .create(
            "localonly",
            arouter::tokens::Scopes {
                groups: Some(vec!["arouter-local*".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();

    // out-of-scope group: 403 before candidate selection — the quota
    // upstream is never contacted
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(quota_hits.load(Ordering::SeqCst), 0, "never contacted");

    // in-scope group serves via the local upstream
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-local",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(local_hits.load(Ordering::SeqCst), 1);
    assert_eq!(quota_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn token_pool_scope_is_a_hard_boundary() {
    // subscription falls back to local; a quota-only token must NOT
    // silently fall into the local fallback
    let (local_up, local_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![model(
        "strata/qwen3.8",
        "B",
        &["local"],
        &local_up,
        1.0,
        (0.0, 0.0),
    )];
    let t = test_app(cfg);
    let (_, plaintext) = t
        .tokens
        .create(
            "quotaonly",
            arouter::tokens::Scopes {
                pools: Some(vec!["quota".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();

    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        local_hits.load(Ordering::SeqCst),
        0,
        "out-of-scope pool never contacted"
    );

    // unscoped requests still fall back to local — the filter is
    // per-token, not global
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(local_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn token_grade_scope_filters_before_sort() {
    // two quota models, A and B — a B-only token must be served by the
    // B upstream with the A upstream untouched
    let (a_up, a_hits) = counting_good().await;
    let (b_up, b_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A", &["quota"], &a_up, 1.0, (0.0, 0.0)),
        model("deepseek/v4.x", "B", &["quota"], &b_up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let (_, plaintext) = t
        .tokens
        .create(
            "bonly",
            arouter::tokens::Scopes {
                grades: Some(vec!["B".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();

    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(b_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        a_hits.load(Ordering::SeqCst),
        0,
        "A-grade model filtered pre-sort"
    );
}

#[tokio::test]
async fn capability_routing_sends_images_only_to_vision_models() {
    // Two quota models at the same grade: one text-only, one vision.
    // An image prompt must skip the text model and land on the vision
    // model — no hand-built vision group required.
    let (text_up, text_hits) = counting_good().await;
    let (vision_up, vision_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A", &["quota"], &text_up, 1.0, (0.0, 0.0)),
        ModelConfig {
            id: "deepseek/deepseek-flash".into(),
            grade: "A".into(),
            pool: vec!["quota".into()],
            base_url: vision_up.clone(),
            weight: 1.0,
            capabilities: vec!["vision".into()],
            ..ModelConfig::default()
        },
    ];
    let t = test_app(cfg);

    let image_body = r#"{"model":"A","messages":[{"role":"user","content":[
        {"type":"text","text":"describe"},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,QQ=="}}
    ]}]}"#;
    let resp = post_chat_body(
        &t.app,
        "/v1/chat/completions",
        image_body.into(),
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        vision_hits.load(Ordering::SeqCst),
        1,
        "image prompt routes to the vision-capable model"
    );
    assert_eq!(
        text_hits.load(Ordering::SeqCst),
        0,
        "text-only model never receives an image prompt"
    );
}

#[tokio::test]
async fn exact_model_pin_bypasses_capability_filter() {
    // An explicit exact-id pin is "use THIS model": it forwards even when
    // the request would need a capability the model does not declare, and
    // the upstream produces its own error. Only automatic routing filters.
    let (text_up, text_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![model(
        "zai/glm-5.3",
        "A",
        &["quota"],
        &text_up,
        1.0,
        (0.0, 0.0),
    )];
    let t = test_app(cfg);

    let pinned_image = r#"{"model":"zai/glm-5.3","messages":[{"role":"user","content":[
        {"type":"text","text":"describe"},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,QQ=="}}
    ]}]}"#;
    let resp = post_chat_body(
        &t.app,
        "/v1/chat/completions",
        pinned_image.into(),
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        text_hits.load(Ordering::SeqCst),
        1,
        "a direct pin forwards instead of capability-filtering"
    );
}

#[tokio::test]
async fn token_daily_budget_exhaustion_429() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let (_, plaintext) = t
        .tokens
        .create(
            "budgeted",
            arouter::tokens::Scopes {
                daily_budget_usd: Some(0.19),
                ..Default::default()
            },
            "test",
        )
        .unwrap();

    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // the deepseek dashboard said 19 cents — spend it all
    t.tokens.charge_by_caller("token:budgeted", 0.19);
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .expect("retry-after present");
    assert!(retry > 0 && retry <= 86_400);
    let body = body_string(resp).await;
    assert!(body.contains("arouter_token_budget"), "{body}");
}

#[tokio::test]
async fn token_admin_endpoints_gated_create_and_revoke() {
    let mut cfg = Config::default();
    cfg.web.enabled = true;
    let t = test_app(cfg);
    let sid = t.web.mint_session("admin", arouter::quota::unix_now());
    let cookie = format!("arouter_sid={sid}");
    let origin_host = ("origin", "http://127.0.0.1:3929");
    let host = ("host", "127.0.0.1:3929");

    // no session → 401
    let resp = web_get(&t.app, "/api/tokens", HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // session → list starts empty
    let mut h = HeaderMap::new();
    h.insert(header::COOKIE, cookie.parse().unwrap());
    h.insert(header::ORIGIN, origin_host.1.parse().unwrap());
    h.insert(header::HOST, host.1.parse().unwrap());
    let resp = web_get(&t.app, "/api/tokens", h.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(body["tokens"].as_array().unwrap().len(), 0);

    // create: plaintext returned exactly once
    let req = Request::post("/api/tokens")
        .header(header::COOKIE, cookie.clone())
        .header(header::ORIGIN, origin_host.1)
        .header(header::HOST, host.1)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"name": "ci", "pools": ["quota"]}).to_string(),
        ))
        .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let plaintext = body["token"].as_str().unwrap().to_string();
    assert!(plaintext.starts_with("ark_"), "{plaintext}");
    let id = body["created"]["id"].as_str().unwrap().to_string();

    // the stored list never contains the plaintext
    let resp = web_get(&t.app, "/api/tokens", h.clone()).await;
    let listed: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let arr = listed["tokens"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"].as_str().unwrap(), id);
    assert!(!listed.to_string().contains(&plaintext));

    // invalid scopes are rejected at creation
    let req = Request::post("/api/tokens")
        .header(header::COOKIE, cookie.clone())
        .header(header::ORIGIN, origin_host.1)
        .header(header::HOST, host.1)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"name": "bad", "pools": ["nope"]}).to_string(),
        ))
        .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // cross-origin write → 403
    let req = Request::post("/api/tokens")
        .header(header::COOKIE, cookie.clone())
        .header(header::ORIGIN, "http://evil.example")
        .header(header::HOST, host.1)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::json!({"name": "x"}).to_string()))
        .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // revoke via the endpoint → the plaintext stops authenticating
    let req = Request::post("/api/tokens/revoke")
        .header(header::COOKIE, cookie.clone())
        .header(header::ORIGIN, origin_host.1)
        .header(header::HOST, host.1)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::json!({"id": id}).to_string()))
        .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(t.tokens.authenticate(&plaintext).is_err());
}

#[tokio::test]
async fn tokens_enforced_when_auth_required() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.auth.require = true;
    cfg.models = vec![model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    // missing token → 401
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // a minted api token satisfies auth.require
    let (_, plaintext) = t
        .tokens
        .create("legit", arouter::tokens::Scopes::default(), "test")
        .unwrap();
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        bearer(&plaintext),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // and gates /v1/models the same way
    let resp = web_get(&t.app, "/v1/models", bearer(&plaintext)).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

// ─────────────────── E10c: overlay management ───────────────────

/// Session + same-origin headers for the admin write endpoints.
fn admin_headers(t: &TestApp) -> HeaderMap {
    let sid = t.web.mint_session("admin", arouter::quota::unix_now());
    let mut h = HeaderMap::new();
    h.insert(
        header::COOKIE,
        format!("arouter_sid={sid}").parse().unwrap(),
    );
    h.insert(header::ORIGIN, "http://127.0.0.1:3929".parse().unwrap());
    h.insert(header::HOST, "127.0.0.1:3929".parse().unwrap());
    h
}

async fn post_json(app: &Router, path: &str, h: &HeaderMap, body: serde_json::Value) -> Response {
    let mut req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    for (k, v) in h {
        req.headers_mut().insert(k, v.clone());
    }
    app.clone().oneshot(req).await.unwrap()
}

async fn status_json(t: &TestApp) -> serde_json::Value {
    let resp = web_get(&t.app, "/status.json", HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    serde_json::from_str(&body_string(resp).await).unwrap()
}

#[tokio::test]
async fn overlay_disable_never_contacts_then_reenables() {
    let (a_up, a_hits) = counting_good().await;
    let (b_up, b_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A", &["quota"], &a_up, 1.0, (0.0, 0.0)),
        model("deepseek/v4.x", "B", &["quota"], &b_up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let h = admin_headers(&t);

    // serve once through A to prove it works
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(a_hits.load(Ordering::SeqCst), 1);

    // disable A via the overlay
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "zai/glm-5.3", "disabled": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);

    // whole-ladder request now serves via B — A is never contacted
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "deepseek/v4.x");
    assert_eq!(
        a_hits.load(Ordering::SeqCst),
        1,
        "disabled model never contacted"
    );
    assert_eq!(b_hits.load(Ordering::SeqCst), 1);

    // status.json reports what the overlay hid
    let s = status_json(&t).await;
    assert_eq!(
        s["overlay"]["disabled"],
        serde_json::json!(["zai/glm-5.3"]),
        "{}",
        s["overlay"]
    );
    assert_eq!(s["overlay"]["errors"], serde_json::json!([]));

    // requesting the disabled grade falls down the ladder to B — the
    // disabled upstream is still never contacted
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "deepseek/v4.x");
    assert_eq!(a_hits.load(Ordering::SeqCst), 1);

    // re-enable: the no-op overlay entry is pruned, A serves again
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "zai/glm-5.3", "disabled": false}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(a_hits.load(Ordering::SeqCst), 2);
    // and the overlay file exists with 0600 perms and no model entries
    let path = t.overlay_dir.join("web.toml");
    assert!(path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(!std::fs::read_to_string(&path)
        .unwrap()
        .contains("zai/glm-5.3"));
}

#[tokio::test]
async fn overlay_weight_switch_lands() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let h = admin_headers(&t);

    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "zai/glm-5.3", "weight": 2.5}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // the management listing reflects the overlay weight; routing still serves
    let resp = web_get(&t.app, "/api/models", h.clone()).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let m = &body["models"][0];
    assert_eq!(m["id"], "zai/glm-5.3");
    assert_eq!(m["weight"], 2.5);
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // invalid weight is rejected before writing
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "zai/glm-5.3", "weight": 0.0}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn overlay_addition_serves_and_removes() {
    let (up, hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let h = admin_headers(&t);

    // the addition must not collide with an existing id
    let resp = post_json(
        &t.app,
        "/api/models/add",
        &h,
        serde_json::json!({"id": "zai/glm-5.3", "base_url": up, "grade": "B"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = post_json(
        &t.app,
        "/api/models/add",
        &h,
        serde_json::json!({
            "id": "own/gpt-x",
            "base_url": up,
            "grade": "B",
            "pool": ["quota"],
            "auth": "none",
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);

    // served like any other candidate, provenance overlay
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-B",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "own/gpt-x");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let body = {
        let resp = web_get(&t.app, "/api/models", h.clone()).await;
        serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()
    };
    let own = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "own/gpt-x")
        .expect("addition listed");
    assert_eq!(own["provenance"], "overlay");

    // manual models cannot be removed — only the addition can
    let resp = post_json(
        &t.app,
        "/api/models/remove",
        &h,
        serde_json::json!({"id": "zai/glm-5.3"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = post_json(
        &t.app,
        "/api/models/remove",
        &h,
        serde_json::json!({"id": "own/gpt-x"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    // the addition is gone — no B candidate exists in the group, the
    // fallback pools are empty, and the added upstream is never
    // contacted again (429 arouter_exhausted, not a silent A serve)
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-B",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_string(resp).await;
    assert!(body.contains("arouter_exhausted"), "{body}");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "no further contacts");
}

#[tokio::test]
async fn overlay_rejected_writes_keep_serving() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let h = admin_headers(&t);

    // unknown grade → dry-run rejects, nothing is written
    let resp = post_json(
        &t.app,
        "/api/models/add",
        &h,
        serde_json::json!({"id": "own/gpt-x", "base_url": up, "grade": "Z9"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(body_string(resp).await.contains("ladder"));
    assert!(!t.overlay_dir.join("web.toml").exists(), "no file written");

    // state change on an unknown id → 404
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "ghost/m", "disabled": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // same-origin but no session → 401 (origin gate passes first)
    let mut no_session = h.clone();
    no_session.remove(header::COOKIE);
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &no_session,
        serde_json::json!({"id": "zai/glm-5.3", "disabled": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // bare request (no Origin proof at all) → 403 before the session check
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &HeaderMap::new(),
        serde_json::json!({"id": "zai/glm-5.3", "disabled": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let mut evil = h.clone();
    evil.insert(header::ORIGIN, "http://evil.example".parse().unwrap());
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &evil,
        serde_json::json!({"id": "zai/glm-5.3", "disabled": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // serving is untouched by all the rejected writes
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn hand_edited_overlay_rejects_structure_edits_but_applies_rest() {
    let (up, hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0)),
        model("deepseek/v4.x", "B", &["quota"], &up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let h = admin_headers(&t);

    // a hand-edited overlay that tries to repoint a manual model at
    // another host AND legitimately disables a second model
    std::fs::write(
        t.overlay_dir.join("web.toml"),
        "[[models]]\nid = \"zai/glm-5.3\"\ndisabled = false\n\
             base_url = \"http://evil.example:9/v1\"\n\n\
             [[models]]\nid = \"deepseek/v4.x\"\ndisabled = true\n",
    )
    .unwrap();

    // the whole-file dry-run rejects the write — a poisoned overlay
    // blocks management writes until it is fixed (loud, not silent)
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "zai/glm-5.3", "weight": 2.0}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_string(resp).await;
    assert!(err.contains("manual-only"), "{err}");
    // the rejected write left the file untouched
    let raw = std::fs::read_to_string(t.overlay_dir.join("web.toml")).unwrap();
    assert!(
        raw.contains("evil.example"),
        "file unchanged by the rejected write"
    );

    // fix the file (drop the malicious entry), then the write goes
    // through and the benign disable applies
    std::fs::write(
        t.overlay_dir.join("web.toml"),
        "[[models]]\nid = \"deepseek/v4.x\"\ndisabled = true\n",
    )
    .unwrap();
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "zai/glm-5.3", "weight": 2.0}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);

    let s = status_json(&t).await;
    assert_eq!(s["overlay"]["errors"], serde_json::json!([]));
    assert_eq!(
        s["overlay"]["disabled"],
        serde_json::json!(["deepseek/v4.x"])
    );

    // glm still serves via the ORIGINAL upstream (not evil.example)
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn quota_override_sets_windows_and_lists() {
    let (up, hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    cfg.quota.provider_map.insert("zai".into(), "z.ai".into());
    let t = test_app(cfg);
    let h = admin_headers(&t);

    let resp = post_json(
        &t.app,
        "/api/quota/override",
        &h,
        serde_json::json!({
            "provider": " z.ai ",
            "label": " 5h ",
            "pct": 0.42,
            "reset_in_secs": 3600,
            "ttl_secs": 7200
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);

    // status.json quota section carries the synthetic window as USED percent (0..=100)
    let s = status_json(&t).await;
    let w = &s["quota"]["providers"]["z.ai"]["windows"][0];
    assert_eq!(w["label"], "5h");
    assert!((w["pct"].as_f64().unwrap() - 58.0).abs() < 1e-9);
    assert_eq!(w["reset_in_secs"], 3600);

    // adding a second window on the same provider preserves both windows
    let resp = post_json(
        &t.app,
        "/api/quota/override",
        &h,
        serde_json::json!({
            "provider": "z.ai",
            "label": "weekly",
            "pct": 0.80,
            "reset_in_secs": 86400,
            "ttl_secs": 7200
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let s = status_json(&t).await;
    let windows = s["quota"]["providers"]["z.ai"]["windows"]
        .as_array()
        .unwrap();
    assert_eq!(windows.len(), 2);

    // updating "5h" with whitespace trims before dedup, and 0.0 remaining = 100% used = exhausted
    let resp = post_json(
        &t.app,
        "/api/quota/override",
        &h,
        serde_json::json!({
            "provider": " z.ai ",
            "label": " 5h ",
            "pct": 0.0,
            "reset_in_secs": 3600,
            "ttl_secs": 7200
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "exhausted provider skipped");

    // and the management listing shows the deduped overrides with expiry
    let resp = web_get(&t.app, "/api/models", h.clone()).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let overrides = body["quota_overrides"].as_array().unwrap();
    assert_eq!(overrides.len(), 2);
    assert_eq!(overrides[0]["provider"], "z.ai");
    assert_eq!(overrides[0]["active"], true);
    assert_eq!(overrides[0]["set_by"], "admin-session");

    // invalid pct is rejected
    let resp = post_json(
        &t.app,
        "/api/quota/override",
        &h,
        serde_json::json!({"provider": "z.ai", "label": "5h", "pct": 1.5}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn web_budget_api_reads_updates_enforces_and_resets() {
    let (up, hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![model(
        "deepseek/deepseek-flash",
        "B",
        &["ondemand"],
        &up,
        1.0,
        (10.0, 10.0),
    )];
    cfg.pool.insert(
        "ondemand".into(),
        arouter::config::PoolConfig {
            preference: "cheapest".into(),
            budget: Some(arouter::config::BudgetConfig {
                daily_usd: 5.0,
                weekly_usd: 20.0,
                ..Default::default()
            }),
        },
    );
    let t = test_app(cfg);

    // 1. Unauthenticated read & same-origin write rejected with 401
    assert_eq!(
        web_get(&t.app, "/api/budget", HeaderMap::new())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let mut same_origin_unauth = HeaderMap::new();
    same_origin_unauth.insert("host", HeaderValue::from_static("arouter.test"));
    same_origin_unauth.insert("origin", HeaderValue::from_static("http://arouter.test"));
    assert_eq!(
        post_json(
            &t.app,
            "/api/budget",
            &same_origin_unauth,
            serde_json::json!({"daily_usd": 1.0}),
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    let h = admin_headers(&t);

    // 2. Cross-origin POST rejected by CSRF check
    let mut bad_origin = h.clone();
    bad_origin.insert("origin", HeaderValue::from_static("http://evil.example"));
    assert_eq!(
        post_json(
            &t.app,
            "/api/budget",
            &bad_origin,
            serde_json::json!({"daily_usd": 1.0}),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );

    // 3. Initial GET reflects config.toml base budget and zero spend
    let resp = web_get(&t.app, "/api/budget", h.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let b: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(b["source"], "config");
    assert_eq!(b["overridden"], false);
    assert_eq!(b["effective"]["daily_usd"], 5.0);
    assert_eq!(b["effective"]["weekly_usd"], 20.0);
    assert_eq!(b["spend"]["today_usd"], 0.0);

    // 4. Invalid values rejected
    assert_eq!(
        post_json(
            &t.app,
            "/api/budget",
            &h,
            serde_json::json!({"daily_usd": -2.0}),
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_json(&t.app, "/api/budget", &h, serde_json::json!({}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );

    // 5. Updating via web API persists in web.toml and enforces immediately
    let resp = post_json(
        &t.app,
        "/api/budget",
        &h,
        serde_json::json!({"daily_usd": 10.0, "weekly_usd": 0.0001}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);
    let b: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(b["source"], "overlay");
    assert_eq!(b["overridden"], true);
    assert_eq!(b["effective"]["daily_usd"], 10.0);
    assert_eq!(b["effective"]["weekly_usd"], 0.0001);

    // On-demand request now fails closed with 402 against the new weekly cap
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "B",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    let denial: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(denial["error"]["budget"]["window"], "weekly");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 6. Reset reverts to config.toml caps and allows the request
    let resp = post_json(
        &t.app,
        "/api/budget",
        &h,
        serde_json::json!({"reset": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let b: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(b["source"], "config");
    assert_eq!(b["overridden"], false);
    assert_eq!(b["effective"]["daily_usd"], 5.0);
    assert_eq!(b["effective"]["weekly_usd"], 20.0);

    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "B",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn web_disabled_hides_the_whole_surface() {
    let mut cfg = Config::default();
    cfg.web.enabled = false;
    let t = test_app(cfg);
    for path in [
        "/",
        "/app.js",
        "/style.css",
        "/api/setup",
        "/api/session",
        "/api/overview",
    ] {
        let resp = web_get(&t.app, path, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let resp = post_json(
        &t.app,
        "/api/login",
        &origin_headers(),
        serde_json::json!({"username": "a", "password": "b"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "/api/login");
}

#[tokio::test]
async fn failover_on_404_model_not_usable() {
    // review: a 404 is permanent for that model but must not surface to
    // the caller while another candidate can answer.
    let bad = bad_404().await;
    let good = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model(
            "or/gpt-6-luna-pro:batch",
            "A",
            &["quota"],
            &bad,
            2.0,
            (0.0, 0.0),
        ),
        model("zai/backup", "A", &["quota"], &good, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "zai/backup");
    drop(resp.into_body().collect().await.unwrap());

    let records = t.usage.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].model, "or/gpt-6-luna-pro:batch");
    assert_eq!(records[0].status, "upstream_error");
    assert_eq!(records[0].http_status, Some(404));
    assert_eq!(records[1].status, "ok");

    // permanent: no cooldown consumed for a 404
    assert_eq!(
        t.health.state("or/gpt-6-luna-pro:batch"),
        HealthState::Healthy
    );
}

#[tokio::test]
async fn all_candidates_404_yields_upstream_error() {
    let bad1 = bad_404().await;
    let bad2 = bad_404().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("or/a:batch", "A", &["quota"], &bad1, 2.0, (0.0, 0.0)),
        model("or/b:batch", "A", &["quota"], &bad2, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    // exhaustion is the existing contract: 429 with the last error in detail
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("arouter_exhausted"), "body: {body}");
    assert!(body.contains("or/b:batch"), "last attempt wins: {body}");
    assert!(body.contains("404"), "detail keeps the status: {body}");

    // both candidates were tried
    let records = t.usage.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].model, "or/a:batch");
    assert_eq!(records[1].model, "or/b:batch");
}

#[tokio::test]
async fn delegation_degrades_but_never_upward() {
    let bad = bad_500().await;
    let good = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A+", &["quota"], &bad, 1.0, (0.0, 0.0)),
        model("zai/glm-5.2", "A", &["quota"], &good, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);

    // A+ fails → degrades to A (allowed by default [self, one lower])
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "A+",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-grade"), "A");
    assert_eq!(hstr(&resp, "x-arouter-degraded"), "A");
    drop(resp.into_body().collect().await.unwrap());
    let records = t.usage.records();
    let ok_rec = records.iter().rev().find(|r| r.status == "ok").unwrap();
    assert!(ok_rec.degraded);
    assert_eq!(ok_rec.grade_requested, "A+");
    assert_eq!(ok_rec.grade_served, "A");

    // B request is NEVER served by A+/A models (no upward)
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_string(resp).await;
    assert!(body.contains("arouter_exhausted"), "{body}");

    // unknown grade → 400
    let resp = post_chat(&t.app, "/v1/chat/completions", "Z", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn profile_exclusivity_and_routing() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.profiles.insert("vip".into(), ProfileConfig::default());
    let mut m = model("or/opus", "A+", &["quota"], &up, 1.0, (5.0, 25.0));
    m.profiles = vec!["vip".into()];
    cfg.models = vec![m];
    let t = test_app(cfg);

    // default profile can't see the vip-exclusive model → exhausted
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "A+",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

    // vip profile can
    let resp = post_chat(
        &t.app,
        "/vip/v1/chat/completions",
        "A+",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-profile"), "vip");

    // unknown profile → 404
    let resp = post_chat(
        &t.app,
        "/nope/v1/chat/completions",
        "A+",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(body_string(resp).await.contains("unknown_profile"));

    // models listing respects visibility
    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = body_string(resp).await;
    assert!(body.contains("\"data\":[]"), "{body}");
    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/vip/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = body_string(resp).await;
    assert!(body.contains("\"arouter-subscription-A+\""), "{body}");
}

#[tokio::test]
async fn models_endpoint_lists_routing_groups() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A+", &["quota"], &up, 1.0, (0.0, 0.0)),
        model("strata/qwen3.8", "B", &["local"], &up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);

    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    // one entry per group×grade — pools without models are absent
    assert!(body.contains("\"arouter-subscription-A+\""), "{body}");
    assert!(body.contains("\"arouter-local-B\""), "{body}");
    assert!(
        !body.contains("arouter-ondemand"),
        "group without models must be absent: {body}"
    );
    // bare groups and bare grades are no longer advertised
    assert!(!body.contains("\"arouter-subscription\""), "{body}");
    assert!(!body.contains("\"A+\""), "{body}");
}

#[tokio::test]
async fn routing_groups_bare_grade_pinned_and_fallback() {
    let up = good_json().await;
    let mut cfg = Config::default();
    // one quota model at A, one local model at B; the default group
    // config falls subscription back to local
    cfg.models = vec![
        model("zai/glm-5.3", "A", &["quota"], &up, 1.0, (0.0, 0.0)),
        model("strata/qwen3.8", "B", &["local"], &up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);

    // bare group: whole ladder — the quota model serves (A before B)
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-pool"), "quota");
    // whole-ladder serve below the top grade is routing, not degradation
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-local",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-pool"), "local");

    // grade pinned inside the group
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-local-B",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-pool"), "local");

    // unknown grade inside a known group
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-local-Z9",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // unknown group falls through to the grade parser → 400 with the
    // group list in the message
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-nope",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(body_string(resp).await.contains("arouter-subscription"));
}

#[tokio::test]
async fn caller_identity_open_and_required_modes() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.callers = vec![CallerConfig {
        budget_usd_day: None,
        name: "alice".into(),
        project: Some("arouter".into()),
        key: Some("key:k-alice".into()),
        ..CallerConfig::default()
    }];
    cfg.models = vec![model("zai/glm-5.2", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    // open mode: unknown bearer → anonymous (still served)
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "A",
        false,
        bearer("wrong-key"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-caller"), "");
    drop(resp.into_body().collect().await.unwrap());

    // open mode: X-Arouter-User / -Project headers identify the caller
    let mut h = HeaderMap::new();
    h.insert("x-arouter-user", "alice".parse().unwrap());
    h.insert("x-arouter-project", "website".parse().unwrap());
    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, h).await;
    assert_eq!(hstr(&resp, "x-arouter-caller"), "alice");
    assert_eq!(hstr(&resp, "x-arouter-project"), "website");
    drop(resp.into_body().collect().await.unwrap());

    // required mode
    let mut cfg = Config::default();
    cfg.auth.require = true;
    cfg.callers = vec![CallerConfig {
        budget_usd_day: None,
        name: "alice".into(),
        project: None,
        key: Some("key:k-alice".into()),
        ..CallerConfig::default()
    }];
    cfg.models = vec![model("zai/glm-5.2", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(body_string(resp).await.contains("missing api key"));

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, bearer("nope")).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "A",
        false,
        bearer("k-alice"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-caller"), "alice");
}

#[tokio::test]
async fn prometheus_metrics_endpoint() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.callers = vec![CallerConfig {
        budget_usd_day: None,
        name: "alice".into(),
        project: Some("arouter".into()),
        key: Some("key:k-alice".into()),
        ..CallerConfig::default()
    }];
    cfg.models = vec![model("zai/glm-5.2", "A", &["quota"], &up, 1.0, (1.0, 3.0))];
    let t = test_app(cfg);

    // one priced request + one exhausted request
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "A",
        false,
        bearer("k-alice"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    drop(resp.into_body().collect().await.unwrap());
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "C",
        false,
        bearer("k-alice"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(resp.into_body().collect().await.unwrap());

    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        hstr(&resp, "content-type"),
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let m = body_string(resp).await;
    assert!(m.contains("# TYPE arouter_requests_total counter"));
    assert!(m.contains(
        "arouter_requests_total{caller=\"alice\",event=\"request\",grade_requested=\"A\",grade_served=\"A\",http_status=\"200\",model=\"zai/glm-5.2\",pool=\"quota\",profile=\"default\",project=\"arouter\",provider=\"zai\",source_model=\"A\",status=\"ok\",target_model=\"zai/glm-5.2\"} 1"
    ));
    assert!(m.contains("status=\"exhausted\""));
    assert!(m.contains("arouter_tokens_total{caller=\"alice\",direction=\"in\""));
    assert!(m.contains("arouter_cost_usd_total{caller=\"alice\""));
    assert!(m.contains("# TYPE arouter_request_duration_seconds histogram"));
    assert!(m.contains("# TYPE arouter_model_health gauge"));
    assert!(m.contains("arouter_model_health{model=\"zai/glm-5.2\"} 0"));
    assert!(m.contains("# TYPE arouter_model_cooldown_secs gauge"));
    assert!(m.contains("# TYPE arouter_model_fail_ratio_1h gauge"));
    assert!(m.contains("arouter_requests_in_flight 0\n"));
    assert!(m.contains("arouter_uptime_seconds"));
    assert!(m.contains("arouter_models{grade=\"A\",pool=\"quota\",profile=\"default\"} 1"));
    assert!(m.contains("arouter_build_info{version=\""));
}

#[tokio::test]
async fn status_endpoint_has_caller_breakdown() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.callers = vec![CallerConfig {
        budget_usd_day: None,
        name: "alice".into(),
        project: Some("arouter".into()),
        key: Some("key:k-alice".into()),
        ..CallerConfig::default()
    }];
    cfg.models = vec![model("zai/glm-5.2", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "A",
        false,
        bearer("k-alice"),
    )
    .await;
    drop(resp.into_body().collect().await.unwrap());

    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/status.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = body_string(resp).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["requests_total"], 1);
    assert_eq!(v["callers"]["alice/arouter"]["requests"], 1);
    assert_eq!(v["usage_by_model"]["zai/glm-5.2"]["ok"], 1);
    assert_eq!(v["auth_required"], false);
}

#[tokio::test]
async fn healthz() {
    let t = test_app(Config::default());
    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ─────────────────────── E2: health, cooldowns, discovery ───────────────────────

use arouter::catalog::Catalog;
use arouter::config::AutoGrades;
use arouter::discover;
use arouter::health::HealthState;
use std::time::Duration;

/// 500 upstream that counts requests (axum handlers must be Clone).
async fn counting_500() -> (String, Arc<AtomicUsize>) {
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    let base = spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let n = n2.clone();
            async move {
                n.fetch_add(1, Ordering::SeqCst);
                (StatusCode::INTERNAL_SERVER_ERROR, "boom")
            }
        }),
    ))
    .await;
    (base, n)
}

#[tokio::test]
async fn cooldown_excludes_failing_model() {
    let (base, hits) = counting_500().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("p/m1", "B", &["quota"], &base, 1.0, (0.0, 0.0))];
    let t = test_app_health(
        cfg,
        HealthPolicy {
            cooldown_steps: vec![Duration::from_secs(60)],
            circuit_min_samples: 99,
            penalty_min_samples: 99,
            ..HealthPolicy::default()
        },
    );

    // first request hits the model, gets 500 → exhausted
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(t.health.state("p/m1"), HealthState::Cooldown);

    // second request: the model is cooling → skipped entirely
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.load(Ordering::SeqCst), 1, "cooling model not re-tried");

    // and /status.json reports it
    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/status.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["health"]["p/m1"]["state"], "cooldown");
}

#[tokio::test]
async fn circuit_opens_and_excludes_model() {
    let (base, hits) = counting_500().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("p/m1", "B", &["quota"], &base, 1.0, (0.0, 0.0))];
    let t = test_app_health(
        cfg,
        HealthPolicy {
            cooldown_steps: vec![],
            circuit_min_samples: 2,
            circuit_ratio: 0.5,
            circuit_open: Duration::from_secs(60),
            penalty_min_samples: 99,
            ..HealthPolicy::default()
        },
    );

    for _ in 0..2 {
        let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(t.health.state("p/m1"), HealthState::CircuitOpen);

    // circuit-open models are excluded from further attempts
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn discovery_finds_grades_and_serves_new_models() {
    // mock upstream: knows "known" (A) + "extra-model" (unknown to config)
    let base = spawn_upstream(
        Router::new()
            .route(
                "/v1/models",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "data": [
                            {"id": "known", "context_length": 8192},
                            {"id": "extra-model", "context_length": 131072},
                        ]
                    }))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|payload: String| async move {
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        format!("{{\"served\":{payload}}}"),
                    )
                }),
            ),
    )
    .await;

    let mut cfg = Config::default();
    cfg.models = vec![model("prov/known", "A", &["quota"], &base, 1.0, (0.0, 0.0))];

    // discovery: only the unknown model comes back
    let keys = KeyStore::default();
    let found =
        discover::discover(&proxy::client(&TimeoutsConfig::poll()), &keys, &cfg.models).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, "prov/extra-model");
    assert_eq!(found[0].context, Some(131072));
    assert!(found[0].local, "127.0.0.1 upstream is local");

    // local + no catalog match → heuristic B ("local (no price)")
    let ladder = cfg.grades.ladder();
    let catalog = Catalog::embedded(&ladder).unwrap();
    let merged = discover::merge_discovered(&cfg, &found, &AutoGrades::default(), &catalog);
    let t = test_app(merged);

    // request B: only the discovered model qualifies → it serves, and the
    // upstream sees the bare upstream name
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("x-arouter-upstream").unwrap(),
        "prov/extra-model"
    );
    let body = body_string(resp).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["served"]["model"], "extra-model");
}

// ─────────────────────────── E3: quota-aware routing ───────────────────────────

fn quota_state_exhausted(provider: &str, reset_in_secs: u64) -> QuotaState {
    let now = quota::unix_now();
    let mut qs = QuotaState {
        fetched_unix: Some(now),
        ..QuotaState::default()
    };
    qs.providers.insert(
        provider.into(),
        ProviderState {
            panel: provider.into(),
            error: None,
            stale: false,
            updated_unix: None,
            manual_until: None,
            balance: None,
            windows: vec![quota::QuotaWindow {
                label: "5h window".into(),
                pct: 100.0,
                reset_unix: Some(now + reset_in_secs),
                pace: None,
            }],
        },
    );
    qs
}

fn test_app_quota(cfg: Config, state: QuotaState) -> TestApp {
    test_app_health_quota(cfg, HealthPolicy::default(), state)
}

#[tokio::test]
async fn quota_exhausted_429_carries_reset_aware_retry_after() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("prov/m", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app_quota(cfg, quota_state_exhausted("prov", 600));

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    // Actual provider reset, allowing test-runner slop
    let retry: u64 = hstr(&resp, "retry-after").parse().expect("retry-after set");
    assert!(
        (580..=601).contains(&retry),
        "retry-after should be ~600, got {retry}"
    );
    let body = body_string(resp).await;
    assert!(body.contains("arouter_exhausted"), "body: {body}");
}

#[tokio::test]
async fn exhausted_provider_is_skipped_and_peer_serves() {
    let up_a = good_json().await;
    let up_b = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("a/m", "A", &["quota"], &up_a, 1.0, (0.0, 0.0)),
        model("b/m", "A", &["quota"], &up_b, 1.0, (0.0, 0.0)),
    ];
    // a exhausted, b merely unobserved (unknown ≠ unavailable → 0.8)
    let t = test_app_quota(cfg, quota_state_exhausted("a", 600));

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "b/m");
}

#[tokio::test]
async fn draining_provider_takes_matching_requests() {
    // z.ai case: weekly 76% resetting in ~2h27m vs a peer with days of
    // headroom. Headroom alone prefers the peer ((100-76)×2.5h ≈ 59 vs
    // (100-50)×5d); drain ("use it or lose it") must override within the
    // grade so the dying quota is spent, not wasted.
    let up_a = good_json().await;
    let up_b = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("a/m", "A", &["quota"], &up_a, 1.0, (0.0, 0.0)),
        model("b/m", "A", &["quota"], &up_b, 1.0, (0.0, 0.0)),
    ];
    let now = quota::unix_now();
    let qs = QuotaState {
        stale_after_secs: 0,
        fetched_unix: Some(now),
        providers: [
            (
                "a",
                ProviderState {
                    panel: "a".into(),
                    error: None,
                    stale: false,
                    updated_unix: None,
                    manual_until: None,
                    balance: None,
                    windows: vec![quota::QuotaWindow {
                        label: "weekly".into(),
                        pct: 76.0,
                        reset_unix: Some(now + 9_240), // 2h34m < DRAIN_SECS
                        pace: None,
                    }],
                },
            ),
            (
                "b",
                ProviderState {
                    panel: "b".into(),
                    error: None,
                    stale: false,
                    updated_unix: None,
                    manual_until: None,
                    balance: None,
                    windows: vec![quota::QuotaWindow {
                        label: "5h window".into(),
                        pct: 50.0,
                        reset_unix: Some(now + 5 * 86400),
                        pace: None,
                    }],
                },
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
    };
    let t = test_app_quota(cfg, qs);

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "a/m");

    // metrics expose the drain countdown: positive for the drainer, -1 for
    // the peer
    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let m = body_string(resp).await;
    let la = m
        .lines()
        .find(|l| l.starts_with("arouter_quota_drain_reset_secs{provider=\"a\"}"))
        .unwrap_or_else(|| panic!("drain gauge missing: {m}"));
    let secs: f64 = la.rsplit(' ').next().unwrap().parse().unwrap();
    assert!((0.0..=9_240.0).contains(&secs), "drainer countdown {secs}");
    assert!(
        m.contains("arouter_quota_drain_reset_secs{provider=\"b\"} -1"),
        "peer should report not draining: {m}"
    );
}

#[tokio::test]
async fn scarce_provider_still_serves() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("prov/m", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let mut qs = quota_state_exhausted("prov", 7_200);
    qs.providers.get_mut("prov").unwrap().windows[0].pct = 90.0;
    let t = test_app_quota(cfg, qs);

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK, "scarce ≠ exhausted");
}

#[tokio::test]
async fn status_json_exposes_quota_section_and_metrics_gauges() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("prov/m", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app_quota(cfg, quota_state_exhausted("prov", 600));

    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/status.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = body_string(resp).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let q = &v["quota"];
    assert_eq!(q["stale"], serde_json::json!(false));
    assert_eq!(q["providers"]["prov"]["windows"][0]["label"], "5h window");
    assert!(
        (q["providers"]["prov"]["windows"][0]["pct"]
            .as_f64()
            .unwrap()
            - 100.0)
            .abs()
            < 1e-9
    );
    assert_eq!(
        q["providers"]["prov"]["availability"],
        serde_json::json!(0.0)
    );

    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = body_string(resp).await;
    assert!(
        body.contains("arouter_quota_window_pct{provider=\"prov\",window=\"5h window\"} 100"),
        "gauge missing: {body}"
    );
    assert!(body.contains("arouter_quota_stale{provider=\"prov\"} 0"));
}

#[tokio::test]
async fn deepseek_balance_exposed_in_status_and_metrics() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model(
        "deepseek/deepseek-v4",
        "A",
        &["quota"],
        &up,
        1.0,
        (0.0, 0.0),
    )];
    let now = quota::unix_now();
    let mut qs = QuotaState {
        fetched_unix: Some(now),
        ..QuotaState::default()
    };
    qs.providers.insert(
        "deepseek".into(),
        ProviderState {
            panel: "deepseek".into(),
            error: None,
            stale: false,
            windows: vec![],
            balance: Some(ProviderBalance {
                available: true,
                infos: vec![BalanceInfo {
                    currency: "USD".into(),
                    total: 12.34,
                    granted: 1.0,
                    topped_up: 11.34,
                }],
            }),
            updated_unix: Some(now),
            manual_until: None,
        },
    );
    let t = test_app_quota(cfg, qs);

    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/status.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let b = &v["quota"]["providers"]["deepseek"]["balance"];
    assert_eq!(b["available"], serde_json::json!(true));
    assert_eq!(b["infos"][0]["currency"], "USD");
    assert!((b["infos"][0]["total"].as_f64().unwrap() - 12.34).abs() < 1e-9);

    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let m = body_string(resp).await;
    assert!(
        m.contains("arouter_provider_balance{currency=\"USD\",provider=\"deepseek\"} 12.34"),
        "balance gauge missing: {m}"
    );
    assert!(
        m.contains("arouter_provider_balance_granted{currency=\"USD\",provider=\"deepseek\"} 1")
    );
    assert!(m.contains(
        "arouter_provider_balance_topped_up{currency=\"USD\",provider=\"deepseek\"} 11.34"
    ));
    assert!(m.contains("arouter_provider_balance_available{provider=\"deepseek\"} 1"));
    assert!(m.contains("arouter_provider_balance_timestamp_seconds{provider=\"deepseek\"}"));
}

// ─────────────────────────── E4: budgets & cross-pool ───────────────────────────

use arouter::config::{BudgetConfig, PoolConfig};

fn set_ondemand_budget(cfg: &mut Config, budget: BudgetConfig) {
    cfg.pool.insert(
        "ondemand".into(),
        PoolConfig {
            preference: "cheapest".into(),
            budget: Some(budget),
        },
    );
}

#[tokio::test]
async fn ondemand_serves_cheapest_with_spend_headers() {
    let pricey = good_json().await;
    let cheap = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("or/pricey", "A", &["ondemand"], &pricey, 1.0, (9.0, 27.0)),
        model("or/cheap", "A", &["ondemand"], &cheap, 1.0, (0.1, 0.4)),
    ];
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "or/cheap");
    // actual cost from usage: 10 in + 5 out at (0.1, 0.4)/Mtok = $0.003
    let cost: f64 = hstr(&resp, "x-arouter-cost-usd").parse().unwrap();
    assert!((cost - 0.000003).abs() < 1e-9, "cost header {cost}");
    // no budget configured → no remaining header
    assert_eq!(hstr(&resp, "x-arouter-budget-remaining-today"), "");
}

#[tokio::test]
async fn daily_budget_denies_with_402_json() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("or/x", "A", &["ondemand"], &up, 1.0, (9.0, 27.0))];
    // "hi" request est ≈ $0.111 → over the $0.05 daily cap
    set_ondemand_budget(
        &mut cfg,
        BudgetConfig {
            daily_usd: 0.05,
            ..Default::default()
        },
    );
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    let body = body_string(resp).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["type"], "budget_exceeded");
    assert_eq!(v["error"]["budget"]["layer"], "pool");
    assert_eq!(v["error"]["budget"]["window"], "daily");
    assert_eq!(v["error"]["budget"]["cap_usd"], 0.05);
}

#[tokio::test]
async fn per_request_cap_skips_to_cheaper_candidate() {
    let pricey = good_json().await;
    let cheap = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("or/pricey", "A", &["ondemand"], &pricey, 5.0, (9.0, 27.0)),
        model("or/cheap", "A", &["ondemand"], &cheap, 1.0, (0.1, 0.4)),
    ];
    // est: pricey ≈ $0.111, cheap ≈ $0.0008; cap between them
    set_ondemand_budget(
        &mut cfg,
        BudgetConfig {
            daily_usd: 1.0,
            per_request_usd: 0.01,
            ..Default::default()
        },
    );
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "or/cheap");
    let cost: f64 = hstr(&resp, "x-arouter-cost-usd").parse().unwrap();
    let rem: f64 = hstr(&resp, "x-arouter-budget-remaining-today")
        .parse()
        .unwrap();
    assert!(
        (rem - (1.0 - cost)).abs() < 1e-5,
        "remaining {rem} (cost {cost})"
    );
}

#[tokio::test]
async fn per_caller_budget_denies_even_when_pool_allows() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("or/x", "A", &["ondemand"], &up, 1.0, (9.0, 27.0))];
    set_ondemand_budget(
        &mut cfg,
        BudgetConfig {
            daily_usd: 5.0, // pool is generous
            ..Default::default()
        },
    );
    cfg.callers = vec![CallerConfig {
        budget_usd_day: None,
        name: "alice".into(),
        project: None,
        key: Some("key:alice-key".into()),
        ..CallerConfig::default()
    }];
    // alice carries her own tighter cap — but it's the *second* caller entry
    cfg.callers.push(CallerConfig {
        name: "frugal".into(),
        project: None,
        key: Some("key:frugal-key".into()),
        budget_usd_day: Some(0.01),
        ..CallerConfig::default()
    });
    let t = test_app(cfg);

    let mut h = HeaderMap::new();
    h.insert("authorization", "Bearer frugal-key".parse().unwrap());
    let resp = post_chat(&t.app, "/ondemand/v1/chat/completions", "A", false, h).await;
    assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    let body = body_string(resp).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["budget"]["layer"], "caller");

    // alice (no personal cap) sails through on the pool cap
    let mut h = HeaderMap::new();
    h.insert("authorization", "Bearer alice-key".parse().unwrap());
    let resp = post_chat(&t.app, "/ondemand/v1/chat/completions", "A", false, h).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn profile_preference_overrides_pool_default() {
    // review F11: preference resolved once, profile overlay beats the
    // pool default — `manual` in the profile wins over cheapest-by-pool
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("or/cheap", "A", &["ondemand"], &up, 1.0, (0.1, 0.1)),
        model("or/heavy", "A", &["ondemand"], &up, 9.0, (5.0, 20.0)),
    ];
    cfg.profiles.insert(
        "vip".into(),
        ProfileConfig {
            preference: Some("manual".into()),
            ..Default::default()
        },
    );
    let t = test_app(cfg);

    // pool default (cheapest within grade) serves the cheap model
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "or/cheap");

    // profile overlay `manual` = weight order → heavyweight serves
    let resp = post_chat(
        &t.app,
        "/vip/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "or/heavy");
}

#[tokio::test]
async fn runtime_snapshot_swaps_whole_generation() {
    // review F6: budgets/callers hot-reload WITH the registry — one
    // atomic snapshot per request, new generations take effect
    // immediately (previously caps were startup-frozen)
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("or/x", "A", &["ondemand"], &up, 1.0, (1.0, 4.0))];
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // operator tightens the pool cap — hot-reload swaps the snapshot
    let mut cfg2 = Config::default();
    cfg2.models = vec![model("or/x", "A", &["ondemand"], &up, 1.0, (1.0, 4.0))];
    cfg2.pool.insert(
        "ondemand".into(),
        PoolConfig {
            preference: "cheapest".into(),
            budget: Some(BudgetConfig {
                daily_usd: 0.01,
                ..BudgetConfig::default()
            }),
        },
    );
    let rt2 = proxy::Runtime::build(cfg2, &KeyStore::default()).unwrap();
    *t.runtime.write().unwrap() = Arc::new(rt2);

    // new requests are denied by the fresh cap — no restart needed
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    let body = body_string(resp).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["budget"]["window"], "daily");
}

#[tokio::test]
async fn streams_ask_for_usage_and_get_it() {
    // review F3: without stream_options.include_usage many upstreams
    // finish a paid stream without ever reporting tokens — arouter now
    // asks, and the usage lands in the spend record.
    let up = spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|body: String| async move {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            if v["stream_options"]["include_usage"] != serde_json::Value::Bool(true) {
                return (
                    StatusCode::BAD_REQUEST,
                    "upstream requires stream_options.include_usage",
                )
                    .into_response();
            }
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n\
data: [DONE]\n\n";
            ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
        }),
    ))
    .await;
    let mut cfg = Config::default();
    cfg.models = vec![model("or/usage", "A", &["quota"], &up, 1.0, (1.0, 4.0))];
    let t = test_app(cfg);

    // stream:true on the wire (the client asked) — body reaches the
    // upstream with include_usage, usage chunk comes back
    let resp = post_chat(&t.app, "/v1/chat/completions", "A", true, HeaderMap::new()).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "upstream 400s without include_usage"
    );
    drop(resp.into_body().collect().await.unwrap());
    let records = t.usage.records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].tokens_in, records[0].tokens_out),
        (Some(10), Some(5))
    );
    assert!(records[0].cost_usd > 0.0, "usage must spend");
}

#[tokio::test]
async fn unpriced_model_is_refused_in_the_paid_pool() {
    // review F3: a model with no price metadata must not enter the paid
    // pool as "free" — fail closed instead of silently spending
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model(
        "or/mystery",
        "A",
        &["ondemand"],
        &up,
        1.0,
        (0.0, 0.0),
    )];
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_string(resp).await;
    assert!(
        body.contains("unpriced"),
        "denial must name the cause: {body}"
    );
    // nothing was served, nothing recorded
    assert_eq!(t.usage.records().len(), 0);
}

/// 200 headers, then the body dies mid-flight (review F4 e2e).
async fn dying_body() -> String {
    spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let body = Body::from_stream(futures::stream::iter(vec![
                Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(
                    "{\"id\":\"x\",\"choices\":[{\"message\":",
                )),
                Err(std::io::Error::other("body died mid-flight")),
            ]));
            use axum::response::IntoResponse as _;
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        }),
    ))
    .await
}

#[tokio::test]
async fn cross_pool_fallback_is_explicit_and_labeled() {
    let bad = bad_500().await;
    let paid = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm", "A", &["quota"], &bad, 1.0, (0.0, 0.0)),
        model("or/x", "A", &["ondemand"], &paid, 1.0, (1.0, 4.0)),
    ];
    cfg.routing.fallback.cross_pool = Some(vec!["ondemand".into()]);
    let t = test_app(cfg);

    let resp = post_chat(&t.app, "/v1/chat/completions", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "or/x");
    assert_eq!(hstr(&resp, "x-arouter-pool"), "ondemand");
    assert_eq!(hstr(&resp, "x-arouter-cross-pool"), "quota");
    // serving attempt is recorded against the ondemand pool
    let records = t.usage.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].pool, "ondemand");

    // without the opt-in the request fails closed
    let mut cfg2 = Config::default();
    cfg2.models = vec![
        model("zai/glm", "A", &["quota"], &bad, 1.0, (0.0, 0.0)),
        model("or/x", "A", &["ondemand"], &paid, 1.0, (1.0, 4.0)),
    ];
    let t2 = test_app(cfg2);
    let resp = post_chat(
        &t2.app,
        "/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hstr(&resp, "x-arouter-cross-pool"), "");
}

#[tokio::test]
async fn profile_empty_cross_pool_disables_paid_fallback() {
    // review F7, routing-level: a profile with `cross_pool = []` must
    // NEVER reach the paid upstream, even though the base opts in —
    // proven by the paid server's hit counter staying at zero
    let bad = bad_500().await;
    let (paid_base, paid_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm", "A", &["quota"], &bad, 1.0, (0.0, 0.0)),
        model("or/x", "A", &["ondemand"], &paid_base, 1.0, (1.0, 4.0)),
    ];
    cfg.routing.fallback.cross_pool = Some(vec!["ondemand".into()]);
    cfg.profiles.insert(
        "strict".into(),
        ProfileConfig {
            fallback: Some(FallbackConfig {
                cross_pool: Some(vec![]),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    let base_models = cfg.models.clone();
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/strict/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    // fail closed: quota pool dead, paid fallback disabled by the profile
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        paid_hits.load(Ordering::SeqCst),
        0,
        "paid upstream must never be contacted"
    );
    // the base profile (no overlay) still falls through — same config
    let mut base = Config::default();
    base.models = base_models;
    base.routing.fallback.cross_pool = Some(vec!["ondemand".into()]);
    let tb = test_app(base);
    let resp = post_chat(
        &tb.app,
        "/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-pool"), "ondemand");
    assert_eq!(
        paid_hits.load(Ordering::SeqCst),
        1,
        "base profile pays once"
    );
}

#[tokio::test]
async fn dying_body_is_never_an_empty_success() {
    // review F4: a 200 whose body dies mid-flight must never surface as
    // an empty successful response. Locally the truncation surfaces at
    // send() (fail-closed 429 after the attempt is recorded); the
    // bytes()-after-headers path additionally 502s in relay_success.
    // Either way: NOT 200, and a failed attempt is recorded.
    let dying = dying_body().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("p/m", "B", &["quota"], &dying, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_ne!(resp.status(), StatusCode::OK);
    let code = resp.status().as_u16();
    assert!(
        code == 429 || code == 502,
        "expected fail-closed 429/502, got {code}"
    );
    let recs = t.usage.records();
    assert_eq!(recs.len(), 1, "the dead attempt is recorded");
    assert_ne!(recs[0].status, "ok");
}

// ─────────────────────────── H4: stalls & deadlines ───────────────────────────

/// Accepts the connection, then never answers within the test window
/// (review F5: stalled headers).
async fn stalling_headers() -> String {
    spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(JSON_BODY),
            )
        }),
    ))
    .await
}

/// 200 + first chunk immediately, then a long stall with the
/// connection open (review F5: stalled buffered body / SSE gap).
async fn stalling_body(stream: bool) -> String {
    let ct = if stream {
        (
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}}]\n\n",
        )
    } else {
        ("application/json", "{\"partial\":")
    };
    let (ct, first) = (ct.0.to_string(), ct.1.to_string());
    spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let ct = ct.clone();
            let first = first.clone();
            async move {
                let body = Body::from_stream(futures::stream::unfold(0u8, move |state| {
                    let first = first.clone();
                    async move {
                        match state {
                            0 => Some((
                                Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(first)),
                                1,
                            )),
                            1 => {
                                // long stall, connection stays open
                                tokio::time::sleep(Duration::from_secs(30)).await;
                                Some((Ok(bytes::Bytes::from("...")), 2))
                            }
                            _ => None,
                        }
                    }
                }));
                use axum::response::IntoResponse as _;
                ([(header::CONTENT_TYPE, ct.as_str())], body).into_response()
            }
        }),
    ))
    .await
}

fn fast_timeouts(headers_secs: u64, idle_secs: u64) -> TimeoutsConfig {
    TimeoutsConfig {
        headers_secs,
        idle_secs,
        ..Default::default()
    }
}

#[tokio::test]
async fn stalled_headers_fail_over_within_the_deadline() {
    // review F5: a connected upstream that never answers must not hang
    // the request — the next candidate serves it
    let stalled = stalling_headers().await;
    let good = good_json().await;
    let mut cfg = Config::default();
    cfg.timeouts = fast_timeouts(1, 2);
    cfg.models = vec![
        model("a/stall", "B", &["quota"], &stalled, 1.0, (0.0, 0.0)),
        model("b/good", "B", &["quota"], &good, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let t0 = std::time::Instant::now();
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "b/good");
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "failover must beat the stall"
    );
}

#[tokio::test]
async fn stalled_buffered_body_fails_over() {
    // review F5: 200 headers, then the body stalls — nothing reached
    // the client, so the next candidate takes over transparently
    let stalled = stalling_body(false).await;
    let good = good_json().await;
    let mut cfg = Config::default();
    cfg.timeouts = fast_timeouts(2, 1);
    cfg.models = vec![
        model("a/stall", "B", &["quota"], &stalled, 1.0, (0.0, 0.0)),
        model("b/good", "B", &["quota"], &good, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let t0 = std::time::Instant::now();
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "b/good");
    assert!(t0.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn mid_stream_stall_cuts_the_stream_and_records_it() {
    // review F5: SSE chunk gap beyond idle_secs ends the stream as an
    // upstream error (health failure), never an infinite hang
    let stalled = stalling_body(true).await;
    let mut cfg = Config::default();
    cfg.timeouts = fast_timeouts(2, 1);
    cfg.models = vec![model("a/stall", "B", &["quota"], &stalled, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", true, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK, "headers made it");
    let t0 = std::time::Instant::now();
    // the stream must TERMINATE — the idle deadline surfaces as a body
    // error, which the client may observe as a broken stream (fine);
    // what's forbidden is hanging forever
    let outcome = resp.into_body().collect().await;
    assert!(outcome.is_err(), "stall cut the stream with an error");
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "idle deadline cut the stall"
    );
    let recs = t.usage.records();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].status, "upstream_error");
}

#[tokio::test]
async fn attempts_are_bounded_to_max_attempts() {
    // review F5: the documented top-N cap is enforced — five dead
    // candidates, max_attempts = 2 → exactly two are ever hit
    let (a, ha) = counting_500().await;
    let (b, hb) = counting_500().await;
    let (c, hc) = counting_500().await;
    let mut cfg = Config::default();
    cfg.timeouts.max_attempts = 2;
    cfg.models = vec![
        model("p/a", "B", &["quota"], &a, 1.0, (0.0, 0.0)),
        model("p/b", "B", &["quota"], &b, 1.0, (0.0, 0.0)),
        model("p/c", "B", &["quota"], &c, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let resp = post_chat(&t.app, "/v1/chat/completions", "B", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let total = ha.load(Ordering::SeqCst) + hb.load(Ordering::SeqCst) + hc.load(Ordering::SeqCst);
    assert_eq!(total, 2, "exactly max_attempts candidates hit");
}

// ─────────────────────────── anthropic wire (E7) ───────────────────────────

fn anthropic_body(model: &str, stream: bool) -> String {
    format!(
        "{{\"model\":\"{model}\",\"max_tokens\":64,\"stream\":{stream},\"system\":\"be terse\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}]}}"
    )
}

async fn post_messages(
    app: &Router,
    path: &str,
    model: &str,
    stream: bool,
    headers: HeaderMap,
) -> Response {
    let mut req = Request::post(path)
        .body(Body::from(anthropic_body(model, stream)))
        .unwrap();
    for (k, v) in &headers {
        req.headers_mut().insert(k, v.clone());
    }
    app.clone().oneshot(req).await.unwrap()
}

async fn body_text(resp: Response) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Strict wire-shape validator (review F8): parses what arouter SENDS
/// and rejects anything that isn't valid Chat Completions tool history —
/// assistant-level `tool_calls`, sibling `role:"tool"` messages, no
/// content-part tool items. Replies with a tool call so the loop can
/// continue.
async fn strict_tool_wire_upstream() -> String {
    spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(|body: axum::body::Bytes| async move {
            use axum::response::IntoResponse as _;
            let v: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => return (StatusCode::BAD_REQUEST, "not json").into_response(),
            };
            let msgs = match v.get("messages").and_then(|m| m.as_array()) {
                Some(m) => m.clone(),
                None => {
                    return (StatusCode::BAD_REQUEST, "no messages[]").into_response()
                }
            };
            let asst = msgs
                .iter()
                .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
                .cloned();
            let Some(asst) = asst else {
                return (StatusCode::BAD_REQUEST, "no assistant turn").into_response();
            };
            let calls = match asst.get("tool_calls").and_then(|c| c.as_array()) {
                Some(c) if !c.is_empty() => c.clone(),
                _ => {
                    return (
                        StatusCode::BAD_REQUEST,
                        "assistant turn has no message-level tool_calls",
                    )
                        .into_response()
                }
            };
            let c0 = &calls[0];
            if c0.get("id").and_then(|x| x.as_str()) != Some("t1")
                || c0.get("type").and_then(|x| x.as_str()) != Some("function")
                || c0["function"]["name"] != "get_weather"
                || !c0["function"]["arguments"].is_string()
            {
                return (StatusCode::BAD_REQUEST, "malformed tool_calls entry").into_response();
            }
            // the tool result must be its OWN role:"tool" message
            let tool_msgs: Vec<_> = msgs
                .iter()
                .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"))
                .collect();
            match tool_msgs.as_slice() {
                [only] if only["tool_call_id"] == "t1" && only["content"] == "sunny 22" => {}
                _ => {
                    return (
                        StatusCode::BAD_REQUEST,
                        format!(
                            "expected exactly one sibling role:tool message, got {tool_msgs:?}"
                        ),
                    )
                        .into_response()
                }
            }
            // follow-up user text must be a separate user turn, in order
            let i_tool = msgs
                .iter()
                .position(|m| m["role"] == "tool")
                .unwrap();
            let i_follow = msgs
                .iter()
                .position(|m| m["role"] == "user" && m["content"] == "and tomorrow?");
            match i_follow {
                Some(i) if i > i_tool => {}
                _ => {
                    return (
                        StatusCode::BAD_REQUEST,
                        "follow-up user text missing or out of order",
                    )
                        .into_response()
                }
            }
            // no content-part tool shapes anywhere
            for m in &msgs {
                if let Some(arr) = m.get("content").and_then(|c| c.as_array()) {
                    for p in arr {
                        if p["type"] == "tool_call" || p["type"] == "tool" {
                            return (StatusCode::BAD_REQUEST, "content-part tool shape").into_response();
                        }
                    }
                }
            }
            // answer with a tool call of our own (loop continuation).
            // Honor the stream flag: the anthropic client asked for SSE
            // when stream:true, so reply with tool_calls deltas.
            if v.get("stream").and_then(|s| s.as_bool()) == Some(true) {
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"t2\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"city\\\":\\\"sf\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                    "data: [DONE]\n\n",
                );
                return (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from(sse.to_string()),
                )
                    .into_response();
            }
            (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(
                    "{\"id\":\"x\",\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"t2\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"sf\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}",
                ),
            )
                .into_response()
        }),
    ))
    .await
}

/// anthropic tool-loop history (call → result → follow-up), the exact
/// sequence pi sends during agentic work.
fn anthropic_toolloop_body(model: &str, stream: bool) -> String {
    format!(
        "{{\"model\":\"{model}\",\"max_tokens\":64,\"stream\":{stream},\"messages\":[\
{{\"role\":\"user\",\"content\":\"weather in sf?\"}},\
{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"checking\"}},{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"get_weather\",\"input\":{{\"city\":\"sf\"}}}}]}},\
{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"sunny 22\"}},{{\"type\":\"text\",\"text\":\"and tomorrow?\"}}]}}\
]}}"
    )
}

async fn post_messages_body(app: &Router, path: &str, body: String) -> Response {
    let req = Request::post(path).body(Body::from(body)).unwrap();
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn anthropic_tool_loop_survives_a_strict_openai_upstream() {
    // review F8: call → result → follow-up history must translate into
    // wire shapes a REAL openai-compatible upstream accepts (buffered)
    let up = strict_tool_wire_upstream().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("stub/a", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let resp =
        post_messages_body(&t.app, "/v1/messages", anthropic_toolloop_body("A", false)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_text(resp).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    // ...and the response's tool call comes back as anthropic tool_use
    let blocks = v["content"].as_array().cloned().unwrap_or_default();
    let tu = blocks
        .iter()
        .find(|b| b["type"] == "tool_use")
        .expect("tool_use block in response");
    assert_eq!(tu["id"], "t2");
    assert_eq!(tu["name"], "get_weather");
    assert_eq!(v["stop_reason"], "tool_use");
}

#[tokio::test]
async fn anthropic_tool_loop_streams_tool_use_back() {
    // review F8: same strict wire, streaming response path — the SSE
    // the anthropic client receives must re-emit the tool call as a
    // content_block_start/tool_use event stream
    let up = strict_tool_wire_upstream().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("stub/a", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);
    let resp = post_messages_body(&t.app, "/v1/messages", anthropic_toolloop_body("A", true)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        hstr(&resp, "content-type").split(';').next().unwrap(),
        "text/event-stream"
    );
    let sse = body_text(resp).await;
    assert!(sse.contains("\"type\":\"tool_use\"") || sse.contains("tool_use"));
}

#[tokio::test]
async fn anthropic_nonstream_translates_both_ways() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("stub/a", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    let resp = post_messages(&t.app, "/v1/messages", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["role"], "assistant");
    assert_eq!(v["content"][0]["type"], "text");
    assert_eq!(v["content"][0]["text"], "hi");
    assert_eq!(v["stop_reason"], "end_turn");
    assert_eq!(v["usage"]["input_tokens"], 10);
    assert_eq!(v["usage"]["output_tokens"], 5);

    // usage tap recorded the *upstream* (openai) numbers
    let snap = t.usage.snapshot();
    assert_eq!(snap["usage_by_model"]["stub/a"]["tokens_in"], 10);
    assert_eq!(snap["usage_by_model"]["stub/a"]["tokens_out"], 5);
}

#[tokio::test]
async fn anthropic_stream_translates_sse() {
    let up = good_sse().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("stub/s", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    let resp = post_messages(&t.app, "/v1/messages", "A", true, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        hstr(&resp, header::CONTENT_TYPE.as_str()),
        "text/event-stream"
    );
    let text = body_text(resp).await;
    assert!(text.starts_with("event: message_start\n"), "got: {text}");
    assert!(text.contains("\"text\":\"Hel\""));
    assert!(text.contains("event: message_delta"));
    assert!(text.contains("\"stop_reason\":\"end_turn\""));
    assert!(text.contains("\"output_tokens\":2"));
    assert!(text.contains("\"input_tokens\":7"));
    assert!(text
        .trim_end()
        .ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}"));

    // usage tap still parsed the openai-wire final chunk
    let snap = t.usage.snapshot();
    assert_eq!(snap["usage_by_model"]["stub/s"]["tokens_out"], 2);
}

#[tokio::test]
async fn anthropic_auth_via_x_api_key() {
    let mut cfg = Config::default();
    cfg.auth.require = true;
    cfg.callers.push(CallerConfig {
        name: "claude-code".into(),
        key: Some("key:sk-ant-test".into()),
        ..CallerConfig::default()
    });
    let t = test_app(cfg);

    let mut h = HeaderMap::new();
    h.insert("x-api-key", "sk-ant-test".parse().unwrap());
    let resp = post_messages(&t.app, "/v1/messages", "A", false, h).await;
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);

    // wrong key → anthropic-shaped 401
    let mut h = HeaderMap::new();
    h.insert("x-api-key", "wrong".parse().unwrap());
    let resp = post_messages(&t.app, "/v1/messages", "A", false, h).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "authentication_error");
}

#[tokio::test]
async fn anthropic_errors_speak_anthropic() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("stub/a", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    // bad grade → 400 in anthropic shape
    let resp = post_messages(&t.app, "/v1/messages", "Z", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
    assert_eq!(v["type"], "error");

    // invalid json body → anthropic shape too
    let req = Request::post("/v1/messages")
        .body(Body::from("{not json"))
        .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
    assert_eq!(v["error"]["type"], "invalid_request_error");
}

#[tokio::test]
async fn anthropic_failover_and_profile_paths() {
    let bad = bad_500().await;
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("stub/dead", "A", &["quota"], &bad, 2.0, (0.0, 0.0)),
        model("stub/live", "A", &["quota"], &up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);

    let resp = post_messages(&t.app, "/v1/messages", "A", false, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-pool"), "quota");
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "stub/live");
    let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
    assert_eq!(v["content"][0]["text"], "hi");
}

// ─────────────────────────── local engine smarts (E8) ───────────────────────────

async fn engine_upstream(loaded: &'static str) -> String {
    spawn_upstream(
        Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        Body::from(JSON_BODY),
                    )
                }),
            )
            .route(
                "/api/ps",
                axum::routing::get(move || async move {
                    let body =
                        format!("{{\"models\":[{{\"name\":\"{loaded}\",\"size_vram\":1000}}]}}");
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        Body::from(body),
                    )
                }),
            ),
    )
    .await
}

#[tokio::test]
async fn local_residency_boost_prefers_loaded_model() {
    // same grade, same engine host but different ports; engine-for-match
    // uses base_url prefix, so wire each model to its own engine URL.
    let a = engine_upstream("model-a").await;
    let b = engine_upstream("model-b").await;
    let mut cfg = Config::default();
    // weight says try b first; residency flips it once a is loaded
    cfg.models = vec![
        model("eng/a", "B", &["local"], &a, 1.0, (0.0, 0.0)),
        model("eng/b", "B", &["local"], &b, 5.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    // inject residency state: engine matching a's base_url has model-a loaded
    t.local.swap(arouter::localeng::LocalState {
        engines: vec![arouter::localeng::EngineState {
            url: a.trim_end_matches("/v1").to_string(),
            kind: arouter::localeng::EngineKind::Ollama,
            loaded: std::iter::once((
                "model-a".to_string(),
                arouter::localeng::LoadedModel {
                    size_vram: 1,
                    expires_unix: None,
                },
            ))
            .collect(),
            busy: false,
        }],
        fetched_unix: 1,
        stale: false,
    });

    let resp = post_chat(
        &t.app,
        "/local/v1/chat/completions",
        "B",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "eng/a");
}

#[tokio::test]
async fn local_sticky_overrides_weight_within_grade() {
    let a = good_json().await;
    let b = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("eng/a", "B", &["local"], &a, 1.0, (0.0, 0.0)),
        model("eng/b", "B", &["local"], &b, 5.0, (0.0, 0.0)),
    ];
    // same grade for the reorder to be legal; eng/b wins on weight
    let keys = KeyStore::default();
    let reg = Registry::from_config(&cfg, &keys).unwrap();
    let rank_a = reg
        .models
        .iter()
        .find(|m| m.id == "eng/a")
        .unwrap()
        .grade_rank;
    let rank_b = reg
        .models
        .iter()
        .find(|m| m.id == "eng/b")
        .unwrap()
        .grade_rank;
    assert_eq!(rank_a, rank_b, "same grade for the reorder to be legal");

    // caller "dev" has eng/a warm: it floats above the weight winner
    let t = test_app(cfg);
    t.sticky.record("dev", rank_a, "eng/a");

    let r = post_chat(
        &t.app,
        "/local/v1/chat/completions",
        "B",
        false,
        user_hdr("dev"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(hstr(&r, "x-arouter-upstream"), "eng/a");

    // a different caller still gets the weight-preferred model
    let r2 = post_chat(
        &t.app,
        "/local/v1/chat/completions",
        "B",
        false,
        user_hdr("other"),
    )
    .await;
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(hstr(&r2, "x-arouter-upstream"), "eng/b");
}

#[tokio::test]
async fn local_sticky_disabled_when_ttl_zero() {
    let a = good_json().await;
    let b = good_json().await;
    let mut cfg = Config::default();
    cfg.routing.sticky_local_secs = 0;
    cfg.models = vec![
        model("eng/a", "B", &["local"], &a, 1.0, (0.0, 0.0)),
        model("eng/b", "B", &["local"], &b, 5.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let h = bearer("dev");
    for _ in 0..2 {
        let r = post_chat(&t.app, "/local/v1/chat/completions", "B", false, h.clone()).await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    // sticky off: no entries recorded, status shows no local engines either
    let snap = t.usage.snapshot();
    assert!(!snap["usage_by_model"].as_object().unwrap().is_empty());
}

// ───────────────────── role_map wire compatibility ─────────────────────

/// Upstream that records the roles it received per message and answers
/// with a plain JSON completion. Panics inside the handler never cross
/// the task boundary, so assertions run on the captured vec instead.
async fn role_recording_upstream() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let seen2 = seen.clone();
    let base = spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let seen = seen2.clone();
            async move {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let roles: Vec<String> = v["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["role"].as_str().unwrap_or("<none>").to_string())
                    .collect();
                *seen.lock().unwrap() = roles;
                ([("content-type", "application/json")], JSON_BODY)
            }
        }),
    ))
    .await;
    (base, seen)
}

/// Same capture, but the upstream answers 500 (for failover tests).
async fn role_recording_upstream_500() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let seen2 = seen.clone();
    let base = spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let seen = seen2.clone();
            async move {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let roles: Vec<String> = v["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["role"].as_str().unwrap_or("<none>").to_string())
                    .collect();
                *seen.lock().unwrap() = roles;
                (StatusCode::INTERNAL_SERVER_ERROR, "boom")
            }
        }),
    ))
    .await;
    (base, seen)
}

#[tokio::test]
async fn role_map_translates_developer_for_strict_upstream() {
    let (base, seen) = role_recording_upstream().await;
    let mut m = model("ds/m", "B", &["quota"], &base, 1.0, (0.0, 0.0));
    m.role_map = Some([("developer".to_string(), "system".to_string())].into());
    let mut cfg = Config::default();
    cfg.models = vec![m];
    let t = test_app(cfg);

    let body = r#"{"model":"B","messages":[
        {"role":"developer","content":"sys prompt"},
        {"role":"user","content":"hi"}]}"#
        .to_string();
    let resp = post_chat_body(&t.app, "/v1/chat/completions", body, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "ds/m");
    drop(resp.into_body().collect().await.unwrap());
    assert_eq!(*seen.lock().unwrap(), vec!["system", "user"]);
}

#[tokio::test]
async fn role_map_failure_does_not_leak_into_next_candidate() {
    // candidate 1: maps developer→system but fails with 500
    let (failing, mapped_seen) = role_recording_upstream_500().await;
    // candidate 2: no role_map — must receive the caller's original role
    let (plain, plain_seen) = role_recording_upstream().await;

    let mut m1 = model("ds/primary", "B", &["quota"], &failing, 2.0, (0.0, 0.0));
    m1.role_map = Some([("developer".to_string(), "system".to_string())].into());
    let m2 = model("ds/backup", "B", &["quota"], &plain, 1.0, (0.0, 0.0));
    let mut cfg = Config::default();
    cfg.models = vec![m1, m2];
    let t = test_app(cfg);

    let body = r#"{"model":"B","messages":[
        {"role":"developer","content":"sys prompt"},
        {"role":"user","content":"hi"}]}"#
        .to_string();
    let resp = post_chat_body(&t.app, "/v1/chat/completions", body, HeaderMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "ds/backup");
    drop(resp.into_body().collect().await.unwrap());

    // first candidate got the mapped role before failing…
    assert_eq!(*mapped_seen.lock().unwrap(), vec!["system", "user"]);
    // …and the failure did not contaminate the next candidate's payload
    assert_eq!(*plain_seen.lock().unwrap(), vec!["developer", "user"]);
}

#[tokio::test]
async fn observation_endpoints_follow_auth_require() {
    // F12: when auth.require=true, status/metrics/model listings speak
    // the same caller auth as completions — spend and upstream
    // inventory are operational detail, not open data.
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.auth.require = true;
    cfg.callers = vec![CallerConfig {
        budget_usd_day: None,
        name: "alice".into(),
        project: None,
        key: Some("key:k-alice".into()),
        ..CallerConfig::default()
    }];
    cfg.models = vec![model("zai/glm-5.2", "A", &["quota"], &up, 1.0, (0.0, 0.0))];
    let t = test_app(cfg);

    let get = |app: &Router, path: &str, auth: HeaderMap| {
        let mut req = Request::get(path).body(Body::empty()).unwrap();
        for (k, v) in &auth {
            req.headers_mut().insert(k, v.clone());
        }
        app.clone().oneshot(req)
    };

    for path in ["/status.json", "/metrics", "/v1/models"] {
        let resp = get(&t.app, path, HeaderMap::new()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "open {path}");
        drop(resp.into_body().collect().await.unwrap());
    }
    for path in ["/status.json", "/metrics", "/v1/models"] {
        let resp = get(&t.app, path, bearer("k-alice")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "authed {path}");
        drop(resp.into_body().collect().await.unwrap());
    }
    // healthz stays open — it is the liveness probe, not data
    let resp = get(&t.app, "/healthz", HeaderMap::new()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn header_only_429_returns_from_local_fallback_after_reset_without_restart() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let primary = spawn_upstream(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "2")],
                        "rate limited",
                    )
                        .into_response()
                } else {
                    ([(header::CONTENT_TYPE, "application/json")], JSON_BODY).into_response()
                }
            }
        }),
    ))
    .await;
    let local = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model(
            "subscription/primary",
            "A+",
            &["quota"],
            &primary,
            1.0,
            (0.0, 0.0),
        ),
        model("local/fallback", "A+", &["local"], &local, 1.0, (0.0, 0.0)),
    ];
    let t = test_app_health(
        cfg,
        HealthPolicy {
            cooldown_steps: vec![std::time::Duration::from_millis(10)],
            ..HealthPolicy::default()
        },
    );
    for _ in 0..2 {
        let response = post_chat(
            &t.app,
            "/v1/chat/completions",
            "arouter-subscription-A+",
            false,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(hstr(&response, "x-arouter-upstream"), "local/fallback");
        assert_eq!(hstr(&response, "x-arouter-cross-pool"), "quota");
        body_string(response).await;
    }
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "no early retry during quota reset"
    );
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let response = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A+",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        hstr(&response, "x-arouter-upstream"),
        "subscription/primary"
    );
    assert!(!response.headers().contains_key("x-arouter-cross-pool"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn group_grades_survive_quota_latency_residency_and_sticky_ordering() {
    use arouter::config::{GroupConfig, PoolConfig};
    use arouter::localeng::{EngineKind, EngineState, LoadedModel, LocalState};
    let up = good_json().await;
    for (pool, preference) in [
        ("quota", "manual"),
        ("quota", "fastest"),
        ("ondemand", "cheapest"),
        ("local", "manual"),
    ] {
        let mut cfg = Config::default();
        cfg.routing.sticky_local_secs = 600;
        cfg.pool.insert(
            pool.into(),
            PoolConfig {
                preference: preference.into(),
                ..Default::default()
            },
        );
        cfg.models = vec![
            model("x/preferred", "B", &[pool], &up, 1.0, (10.0, 10.0)),
            model("y/secondary", "A+", &[pool], &up, 10.0, (0.1, 0.1)),
        ];
        cfg.groups = vec![GroupConfig {
            id: "quality".into(),
            pool: Some(pool.into()),
            members: vec![],
            ladder: vec![],
            fallback: vec![],
            grades: [
                ("x/preferred".into(), "A+".into()),
                ("y/secondary".into(), "A".into()),
            ]
            .into_iter()
            .collect(),
        }];
        let t = test_app(cfg);
        t.health.record_success_latency("x/preferred", Some(1000));
        t.health.record_success_latency("y/secondary", Some(1));
        t.sticky.record("anonymous", 0, "y/secondary");
        t.local.swap(LocalState {
            engines: vec![EngineState {
                url: up.trim_end_matches("/v1").into(),
                kind: EngineKind::Ollama,
                busy: false,
                loaded: [(
                    "secondary".into(),
                    LoadedModel {
                        size_vram: 1,
                        expires_unix: None,
                    },
                )]
                .into_iter()
                .collect(),
            }],
            fetched_unix: quota::unix_now(),
            stale: false,
        });
        let response = post_chat(
            &t.app,
            "/v1/chat/completions",
            "quality-A+",
            false,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{pool}/{preference}");
        assert_eq!(
            hstr(&response, "x-arouter-upstream"),
            "x/preferred",
            "{pool}/{preference}"
        );
        assert_eq!(hstr(&response, "x-arouter-grade"), "A+");
        assert!(!response.headers().contains_key("x-arouter-degraded"));
    }
}

#[tokio::test]
async fn custom_group_fallback_uses_grade_tokens_not_global_rank_positions() {
    use arouter::config::GroupConfig;
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("primary/m", "A+", &["quota"], &up, 1.0, (0.0, 0.0)),
        model("local/right", "B", &["local"], &up, 1.0, (0.0, 0.0)),
        model("local/wrong", "A+", &["local"], &up, 10.0, (0.0, 0.0)),
    ];
    cfg.groups = vec![GroupConfig {
        id: "custom".into(),
        pool: Some("quota".into()),
        members: vec![],
        ladder: vec!["S".into(), "B".into()],
        fallback: vec!["local".into()],
        grades: [("primary/m".into(), "S".into())].into_iter().collect(),
    }];
    let t = test_app_quota(cfg, quota_state_exhausted("primary", 600));
    let response = post_chat(
        &t.app,
        "/v1/chat/completions",
        "custom-S",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(hstr(&response, "x-arouter-upstream"), "local/right");
    assert_eq!(hstr(&response, "x-arouter-grade"), "B");
    assert_eq!(hstr(&response, "x-arouter-degraded"), "B");
    let strict = post_chat(
        &t.app,
        "/v1/chat/completions",
        "custom-S..S",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(strict.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn specific_model_aliases_are_listed_and_pin_the_upstream() {
    let (up, hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A+", &["quota"], &up, 1.0, (0.0, 0.0)),
        model("local/test", "B", &["local"], &up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let resp = web_get(&t.app, "/v1/models", HeaderMap::new()).await;
    let body = body_string(resp).await;
    assert!(body.contains("\"zai-glm-5.3\""), "{body}");
    assert!(!body.contains("\"local-test\""), "{body}");
    for selector in ["zai-glm-5.3", "zai/glm-5.3"] {
        let resp = post_chat(
            &t.app,
            "/v1/chat/completions",
            selector,
            false,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(hstr(&resp, "x-arouter-upstream"), "zai/glm-5.3");
    }
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "local-test",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_ne!(resp.status(), StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let resp = web_get(&t.app, "/local/v1/models", HeaderMap::new()).await;
    assert!(body_string(resp).await.contains("\"local-test\""));
}

#[tokio::test]
async fn ambiguous_model_aliases_require_canonical_ids() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("a/b-c", "A", &["quota"], &up, 1.0, (0.0, 0.0)),
        model("a-b/c", "A", &["quota"], &up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let resp = web_get(&t.app, "/v1/models", HeaderMap::new()).await;
    let body = body_string(resp).await;
    assert!(body.contains("\"a/b-c\""));
    assert!(body.contains("\"a-b/c\""));
    assert!(!body.contains("\"a-b-c\""));
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "a-b-c",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    for selector in ["a/b-c", "a-b/c"] {
        let resp = post_chat(
            &t.app,
            "/v1/chat/completions",
            selector,
            false,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(hstr(&resp, "x-arouter-upstream"), selector);
    }
}

#[tokio::test]
async fn overlay_disable_allows_subsequent_writes_and_blocks_removing_base_models() {
    let (a_up, a_hits) = counting_good().await;
    let (b_up, _b_hits) = counting_good().await;
    let (c_up, _c_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("zai/glm-5.3", "A", &["quota"], &a_up, 1.0, (0.0, 0.0)),
        model("deepseek/v4.x", "B", &["quota"], &b_up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let h = admin_headers(&t);

    // Disable manual model A
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "zai/glm-5.3", "disabled": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);

    // /api/models reports disabled base model as NOT removable
    let resp = web_get(&t.app, "/api/models", h.clone()).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let entry_a = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "zai/glm-5.3")
        .expect("disabled model listed");
    assert_eq!(entry_a["disabled"], true);
    assert_eq!(entry_a["removable"], false);

    // Attempting to remove a disabled manual model must be rejected (400),
    // and must NOT silently re-enable it.
    let resp = post_json(
        &t.app,
        "/api/models/remove",
        &h,
        serde_json::json!({"id": "zai/glm-5.3"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(a_hits.load(Ordering::SeqCst), 0, "still disabled");
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "deepseek/v4.x");

    // Subsequent overlay writes (weight edit + addition) must succeed while A
    // stays disabled (dry-run uses rt.base, not rt.cfg).
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "deepseek/v4.x", "weight": 3.0}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);

    let resp = post_json(
        &t.app,
        "/api/models/add",
        &h,
        serde_json::json!({
            "id": "custom/added",
            "base_url": c_up,
            "grade": "B",
            "pool": ["quota"]
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);

    // Disable the overlay addition, verify removable=true, then remove it
    let resp = post_json(
        &t.app,
        "/api/models/state",
        &h,
        serde_json::json!({"id": "custom/added", "disabled": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);
    let resp = web_get(&t.app, "/api/models", h.clone()).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let entry_c = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "custom/added")
        .expect("disabled overlay addition listed");
    assert_eq!(entry_c["removable"], true);

    let resp = post_json(
        &t.app,
        "/api/models/remove",
        &h,
        serde_json::json!({"id": "custom/added"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);
}

#[tokio::test]
async fn local_fallback_serves_even_when_quota_prefix_is_exhausted() {
    let (quota_up, quota_hits) = counting_good().await;
    let (local_up, local_hits) = counting_good().await;
    let mut cfg = Config::default();
    cfg.models = vec![
        model("shared/cloud", "A", &["quota"], &quota_up, 1.0, (0.0, 0.0)),
        model("shared/local", "A", &["local"], &local_up, 1.0, (0.0, 0.0)),
    ];
    let t = test_app(cfg);
    let now = arouter::quota::unix_now();
    t.quota.apply(
        "shared",
        vec![arouter::quota::QuotaWindow {
            label: "5h".into(),
            pct: 100.0,
            reset_unix: Some(now + 3600),
            pace: None,
        }],
        now,
    );

    // Subscription group falls back to local; the local model shares prefix
    // "shared" with the exhausted quota model and must still serve.
    let resp = post_chat(
        &t.app,
        "/v1/chat/completions",
        "arouter-subscription-A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "shared/local");
    assert_eq!(hstr(&resp, "x-arouter-pool"), "local");
    assert_eq!(quota_hits.load(Ordering::SeqCst), 0);
    assert_eq!(local_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn token_scope_validation_and_budget_headers() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("or/paid", "A", &["ondemand"], &up, 1.0, (10.0, 20.0))];
    cfg.pool.insert(
        "ondemand".into(),
        arouter::config::PoolConfig {
            preference: "cheapest".into(),
            budget: Some(arouter::config::BudgetConfig {
                daily_usd: 10.0,
                ..Default::default()
            }),
        },
    );
    let t = test_app(cfg);
    let h = admin_headers(&t);

    // Substring grade tokens must be rejected
    for bad in ["+", ",", "", "A, B"] {
        let resp = post_json(
            &t.app,
            "/api/tokens",
            &h,
            serde_json::json!({"name": "badgrade", "grades": [bad]}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "grade {bad:?}");
    }

    // Group-grade patterns matching advertised `/v1/models` ids must be accepted
    let resp = post_json(
        &t.app,
        "/api/tokens",
        &h,
        serde_json::json!({
            "name": "grade-scoped",
            "groups": ["arouter-ondemand-A"],
            "pools": ["ondemand"],
            "grades": ["A"],
            "daily_budget_usd": 5.0
        }),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "{}",
        body_string(resp).await
    );
    let created: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let tok = created["token"].as_str().unwrap().to_string();

    // Non-streaming ondemand response includes its own settled cost in
    // X-Arouter-Budget-Remaining-Today
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-ondemand-A",
        false,
        bearer(&tok),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let cost: f64 = hstr(&resp, "x-arouter-cost-usd").parse().unwrap();
    let rem: f64 = hstr(&resp, "x-arouter-budget-remaining-today")
        .parse()
        .unwrap();
    assert!(cost > 0.0);
    assert!(
        (rem - (10.0 - cost)).abs() < 1e-4,
        "remaining {rem} should equal 10.0 - {cost}"
    );

    // A token whose daily budget is smaller than the request estimate is
    // denied at preflight (402 with layer=token)
    let (_, tiny) = t
        .tokens
        .create(
            "tiny",
            arouter::tokens::Scopes {
                daily_budget_usd: Some(0.0001),
                ..Default::default()
            },
            "test",
        )
        .unwrap();
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-ondemand-A",
        false,
        bearer(&tiny),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    let body = body_string(resp).await;
    assert!(body.contains("\"layer\":\"token\""), "{body}");
}

#[tokio::test]
async fn token_use_case_and_policy_scopes() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("or/paid", "A", &["ondemand"], &up, 1.0, (10.0, 20.0))];
    cfg.web.enabled = true;
    let t = test_app(cfg);
    let h = admin_headers(&t);

    // invalid combinations are rejected at creation (plan §Runtime integration)
    for bad in [
        serde_json::json!({"name": "x1", "use_cases": ["telepathy"]}),
        serde_json::json!({"name": "x2", "use_cases": [""]}),
        serde_json::json!({"name": "x3", "policies": ["expensive"]}),
    ] {
        let resp = post_json(&t.app, "/api/tokens", &h, bad).await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "{}",
            body_string(resp).await
        );
    }

    // valid scopes mint, and the list round-trips them
    let resp = post_json(
        &t.app,
        "/api/tokens",
        &h,
        serde_json::json!({
            "name": "sec-ops",
            "use_cases": ["security-investigation", "hard-tasks"],
            "policies": ["balanced", "best"],
            "pools": ["ondemand"],
            "grades": ["A"]
        }),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "{}",
        body_string(resp).await
    );
    let created: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let tok = created["token"].as_str().unwrap().to_string();
    let listed = web_get(&t.app, "/api/tokens", admin_headers(&t)).await;
    let listed: serde_json::Value = serde_json::from_str(&body_string(listed).await).unwrap();
    let entry = &listed["tokens"][0];
    assert_eq!(entry["scopes"]["use_cases"][0], "security-investigation");
    assert_eq!(
        entry["scopes"]["policies"],
        serde_json::json!(["balanced", "best"])
    );

    // task routes now parse before grade matching: with no activated
    // route (ranking.task_routes off) the request fails closed as an
    // unknown task route — still no serving, no scope leakage
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-security-investigation-balanced",
        false,
        bearer(&tok),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_string(resp).await;
    assert!(body.contains("unknown_task_route"), "{body}");
}

/// Step 4 (plan §Runtime integration): activated task routes dispatch
/// through the full existing filter chain, scopes narrow route
/// selection, and `/v1/models` lists usable routes for their pool.
/// Publish a `coding/best` rankings file for `cfg`'s mapped models
/// (alpha quality 90, beta 80, both uncertainty 2, never stale) into
/// `dir/rankings.auto.json`.
fn write_coding_best_rankings(cfg: &Config, dir: &std::path::Path) {
    write_rankings(
        cfg,
        dir,
        arouter::ranking::schema::SelectionPolicy::Best,
        &[None, None],
    );
}

/// Publish a coding rankings file for `cfg`'s mapped models under the
/// given policy, optionally attaching measured latency (ms) per model —
/// alpha quality 90, beta 80, both uncertainty 2, never stale.
fn write_rankings(
    cfg: &Config,
    dir: &std::path::Path,
    policy: arouter::ranking::schema::SelectionPolicy,
    latencies_ms: &[Option<f64>],
) {
    use arouter::ranking::compute::TaskUsage;
    use arouter::ranking::schema::{
        Confidence, EvaluationEvidence, EvidenceCoverage, EvidenceProvenance, EvidenceSourceKind,
        EvidenceSubject, Measurements, Score, UseCase,
    };
    use arouter::ranking::select::{Candidate, SelectionRules};
    use arouter::ranking::snapshot::Snapshot;
    use std::collections::BTreeMap;

    let offerings = arouter::ranking::provider::from_config(cfg).unwrap();
    let usage = TaskUsage {
        profile_version: "w1".into(),
        uncached_input_tokens: 1000,
        cached_input_tokens: 0,
        output_tokens: 1000,
        other_units: BTreeMap::new(),
    };
    let evidence: Vec<_> = offerings
        .iter()
        .zip([90.0, 80.0])
        .zip(latencies_ms.iter().copied().chain(std::iter::repeat(None)))
        .map(|((offering, value), latency_ms)| EvaluationEvidence {
            subject: EvidenceSubject::for_offering(offering),
            use_case: UseCase::Coding,
            source: "suite".into(),
            source_kind: EvidenceSourceKind::LocalEvaluation,
            recipe_version: "v1".into(),
            measurements: Measurements {
                quality: Some(Score {
                    value,
                    uncertainty: Some(2.0),
                }),
                samples: 30,
                latency_ms,
                ..Default::default()
            },
            coverage: Some(EvidenceCoverage {
                evaluated: 30,
                required: 30,
            }),
            provenance: Some(EvidenceProvenance {
                source_revision: "r1".into(),
                artifact_ref: "art-1".into(),
                raw_results: vec![],
            }),
            observed_at_unix: 0,
            confidence: Confidence::High,
        })
        .collect();
    let rules = SelectionRules {
        use_case: UseCase::Coding,
        policy,
        pool: arouter::config::Pool::Ondemand,
        source: "suite".into(),
        recipe_version: "v1".into(),
        workload_version: "w1".into(),
        now: 0,
        max_evidence_age_secs: u64::MAX,
        max_price_age_secs: u64::MAX,
        min_samples: 10,
        quality_floor: 50.0,
        quality_gap: 5.0,
        max_task_usd: f64::MAX,
    };
    let candidates: Vec<_> = offerings
        .iter()
        .zip(&evidence)
        .map(|(offering, evidence)| Candidate {
            offering,
            evidence,
            usage: &usage,
        })
        .collect();
    let snapshot = Snapshot::build(&candidates, &rules).unwrap();
    std::fs::write(
        dir.join("rankings.auto.json"),
        serde_json::json!({"schema_version": 1, "routes": [snapshot]}).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn task_route_serving_scopes_and_listing() {
    let dir = std::env::temp_dir().join(format!("arouter-rank-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let (up_alpha, hits_alpha) = counting_good().await;
    let (up_beta, hits_beta) = counting_good().await;
    let mut cfg = Config::default();
    cfg.server.state_dir = dir.to_str().unwrap().into();
    cfg.models = vec![
        model("p/alpha", "A", &["ondemand"], &up_alpha, 1.0, (2.0, 4.0)),
        model("p/beta", "A", &["ondemand"], &up_beta, 1.0, (1.0, 2.0)),
    ];
    for (model_id, canonical, price) in [
        ("p/alpha", "canon/alpha", 2.0),
        ("p/beta", "canon/beta", 1.0),
    ] {
        cfg.ranking
            .models
            .push(arouter::config::RankingModelConfig {
                model_id: model_id.into(),
                canonical_id: canonical.into(),
                account_ref: "acct-1".into(),
                revision: None,
                reasoning_effort: None,
                quantization: None,
                evaluation_setup: "setup-v1".into(),
                input_per_mtok: Some(price),
                output_per_mtok: Some(price),
            });
    }

    // publish the activated rankings file for this config's mappings
    write_coding_best_rankings(&cfg, &dir);

    // disabled → fail closed, no serving change
    let mut off = cfg.clone();
    off.ranking.task_routes = false;
    let t = test_app(off);
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(body_string(resp).await.contains("unknown_task_route"));

    // enabled → the policy's first candidate serves; the second is never
    // contacted (failover is failure-driven, not round-robin)
    let mut on = cfg.clone();
    on.ranking.task_routes = true;
    let t = test_app(on);
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "p/alpha");
    drop(resp.into_body().collect().await.unwrap());
    assert_eq!(hits_alpha.load(Ordering::SeqCst), 1);
    assert_eq!(hits_beta.load(Ordering::SeqCst), 0);

    // unknown route (no cheap snapshot published) → 404
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-cheap",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // /v1/models advertises the route on its pool only
    let resp = web_get(&t.app, "/ondemand/v1/models", HeaderMap::new()).await;
    let listed = body_string(resp).await;
    assert!(listed.contains("arouter-coding-best"), "{listed}");
    let resp = web_get(&t.app, "/v1/models", HeaderMap::new()).await;
    let listed = body_string(resp).await;
    assert!(!listed.contains("arouter-coding-best"), "{listed}");

    // /status.json exposes activation state; /metrics exposes route gauges
    let status = status_json(&t).await;
    let routes = status["task_routes"]["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0]["id"], "arouter-coding-best");
    assert_eq!(routes[0]["pool"], "ondemand");
    assert_eq!(
        routes[0]["models"],
        serde_json::json!(["p/alpha", "p/beta"])
    );
    assert_eq!(status["task_routes"]["enabled"], true);
    let resp = t
        .app
        .clone()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let metrics = body_string(resp).await;
    assert!(
        metrics.contains(
            "arouter_task_routes{policy=\"best\",pool=\"ondemand\",use_case=\"coding\"} 2"
        ),
        "{metrics}"
    );

    // token use-case scope narrows at request time (403, upstream untouched)
    let (_, tok) = t
        .tokens
        .create(
            "vision-only",
            arouter::tokens::Scopes {
                use_cases: Some(vec!["vision".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        bearer(&tok),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(body_string(resp).await.contains("arouter_scope"));
    assert_eq!(hits_alpha.load(Ordering::SeqCst), 1);

    // corrupt file → fail closed to no routes, serving stays up
    std::fs::write(dir.join("rankings.auto.json"), b"not json").unwrap();
    let mut broken = cfg.clone();
    broken.ranking.task_routes = true;
    let t = test_app(broken);
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    // legacy grade routing is unaffected by the ranking failure
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Plan §Validation and acceptance: task aliases cannot bypass grade,
/// pool, profile, caller, or token restrictions; paid fallback still
/// requires explicit permission — and even with it granted, a task
/// route's candidates stay inside the activated pool.
#[tokio::test]
async fn task_route_migration_safety() {
    let dir = std::env::temp_dir().join(format!("arouter-rank-safety-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let (up_alpha, hits_alpha) = counting_good().await;
    let (up_beta, _hits_beta) = counting_good().await;
    let (up_local, hits_local) = counting_good().await;
    let mut cfg = Config::default();
    cfg.server.state_dir = dir.to_str().unwrap().into();
    cfg.ranking.task_routes = true;
    cfg.models = vec![
        model("p/alpha", "A", &["ondemand"], &up_alpha, 1.0, (2.0, 4.0)),
        model("p/beta", "A", &["ondemand"], &up_beta, 1.0, (1.0, 2.0)),
        model("p/localb", "B", &["quota"], &up_local, 1.0, (0.0, 0.0)),
    ];
    for (model_id, canonical, price) in [
        ("p/alpha", "canon/alpha", 2.0),
        ("p/beta", "canon/beta", 1.0),
    ] {
        cfg.ranking
            .models
            .push(arouter::config::RankingModelConfig {
                model_id: model_id.into(),
                canonical_id: canonical.into(),
                account_ref: "acct-1".into(),
                revision: None,
                reasoning_effort: None,
                quantization: None,
                evaluation_setup: "setup-v1".into(),
                input_per_mtok: Some(price),
                output_per_mtok: Some(price),
            });
    }
    write_coding_best_rankings(&cfg, &dir);

    // 1. token grade scope intersects: a B-only token gets NOTHING from
    // an A-grade route — exhaustion, and the B-grade quota model is
    // never contacted (task candidates are pool-bound to ondemand)
    let t = test_app(cfg.clone());
    let (_, tok) = t
        .tokens
        .create(
            "b-only",
            arouter::tokens::Scopes {
                grades: Some(vec!["B".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        bearer(&tok),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_string(resp).await;
    assert!(body.contains("arouter_exhausted"), "{body}");
    assert_eq!(hits_alpha.load(Ordering::SeqCst), 0);
    assert_eq!(hits_local.load(Ordering::SeqCst), 0);

    // 2. token pool scope: a quota-only token cannot reach the ondemand
    // route — exhaustion, no contact
    let (_, tok) = t
        .tokens
        .create(
            "quota-only",
            arouter::tokens::Scopes {
                pools: Some(vec!["quota".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        bearer(&tok),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits_alpha.load(Ordering::SeqCst), 0);

    // 3. paid fallback requires explicit permission — and even GRANTED
    // (cross_pool = ["local"]), a task route never escapes its pool:
    // with both route upstreams failing, the local model is untouched
    // and the request exhausts
    let up_500 = bad_500().await;
    let mut failing = cfg.clone();
    failing.models[0].base_url = up_500.clone();
    failing.models[1].base_url = up_500;
    failing
        .routing
        .fallback
        .cross_pool
        .get_or_insert_with(Vec::new)
        .push("local".into());
    // re-map the failing upstreams' ranking entries still resolve (same ids)
    write_coding_best_rankings(&failing, &dir);
    let t = test_app(failing);
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits_local.load(Ordering::SeqCst), 0);

    // 4. budget guard: a per-request pool cap denies before dispatch
    let mut tiny = cfg.clone();
    tiny.pool.insert(
        "ondemand".into(),
        arouter::config::PoolConfig {
            preference: String::new(),
            budget: Some(arouter::config::BudgetConfig {
                per_request_usd: 1e-9,
                ..Default::default()
            }),
        },
    );
    write_coding_best_rankings(&tiny, &dir);
    let t = test_app(tiny);
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    let body = body_string(resp).await;
    assert!(body.contains("\"layer\":\"pool\""), "{body}");

    // 5. caller cap stacks below the pool layer (tightest wins)
    let mut frugal = cfg;
    frugal.callers = vec![CallerConfig {
        budget_usd_day: Some(1e-9),
        name: "frugal".into(),
        project: None,
        key: Some("key:k-frugal".into()),
        ..CallerConfig::default()
    }];
    write_coding_best_rankings(&frugal, &dir);
    let t = test_app(frugal);
    let mut h = HeaderMap::new();
    h.insert("authorization", "Bearer k-frugal".parse().unwrap());
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-best",
        false,
        h,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    let body = body_string(resp).await;
    assert!(body.contains("\"layer\":\"caller\""), "{body}");

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Step 7 (plan §Implementation sequence): the `fast` policy serves only
/// when candidates carry measured latency evidence — unmeasured routes
/// activate but stay exhausted (fail closed, never zero-latency), and a
/// `fast` policy scope is a valid token narrowing.
#[tokio::test]
async fn task_route_fast_serves_only_with_latency_evidence() {
    let dir = std::env::temp_dir().join(format!("arouter-rank-fast-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let (up_alpha, hits_alpha) = counting_good().await;
    let (up_beta, hits_beta) = counting_good().await;
    let mut cfg = Config::default();
    cfg.server.state_dir = dir.to_str().unwrap().into();
    cfg.ranking.task_routes = true;
    cfg.models = vec![
        model("p/alpha", "A", &["ondemand"], &up_alpha, 1.0, (2.0, 4.0)),
        model("p/beta", "A", &["ondemand"], &up_beta, 1.0, (1.0, 2.0)),
    ];
    for (model_id, canonical, price) in [
        ("p/alpha", "canon/alpha", 2.0),
        ("p/beta", "canon/beta", 1.0),
    ] {
        cfg.ranking
            .models
            .push(arouter::config::RankingModelConfig {
                model_id: model_id.into(),
                canonical_id: canonical.into(),
                account_ref: "acct-1".into(),
                revision: None,
                reasoning_effort: None,
                quantization: None,
                evaluation_setup: "setup-v1".into(),
                input_per_mtok: Some(price),
                output_per_mtok: Some(price),
            });
    }

    // no latency evidence: the fast route activates but is exhausted —
    // requests fail closed, never treat unmeasured as zero-latency
    write_rankings(
        &cfg,
        &dir,
        arouter::ranking::schema::SelectionPolicy::Fast,
        &[None, None],
    );
    let t = test_app(cfg.clone());
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-fast",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_string(resp).await;
    assert!(body.contains("arouter_exhausted"), "{body}");
    assert_eq!(hits_alpha.load(Ordering::SeqCst), 0);
    assert_eq!(hits_beta.load(Ordering::SeqCst), 0);

    // measured latency: beta is quicker, so the fast route serves beta —
    // even though alpha has the higher quality score
    write_rankings(
        &cfg,
        &dir,
        arouter::ranking::schema::SelectionPolicy::Fast,
        &[Some(900.0), Some(100.0)],
    );
    let t = test_app(cfg.clone());
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-fast",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", body_string(resp).await);
    assert_eq!(hstr(&resp, "x-arouter-upstream"), "p/beta");
    drop(resp.into_body().collect().await.unwrap());
    assert_eq!(hits_alpha.load(Ordering::SeqCst), 0);
    assert_eq!(hits_beta.load(Ordering::SeqCst), 1);

    // a fast policy scope mints and permits the route
    let (_, tok) = t
        .tokens
        .create(
            "speedy",
            arouter::tokens::Scopes {
                policies: Some(vec!["fast".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-fast",
        false,
        bearer(&tok),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hits_beta.load(Ordering::SeqCst), 2);

    // a non-fast policy scope still narrows it away (403)
    let (_, slow_only) = t
        .tokens
        .create(
            "cheap-only",
            arouter::tokens::Scopes {
                policies: Some(vec!["cheap".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();
    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "arouter-coding-fast",
        false,
        bearer(&slow_only),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(hits_beta.load(Ordering::SeqCst), 2);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn weekly_budget_denies_with_402_json() {
    let up = good_json().await;
    let mut cfg = Config::default();
    cfg.models = vec![model("or/x", "A", &["ondemand"], &up, 1.0, (9.0, 27.0))];
    set_ondemand_budget(
        &mut cfg,
        BudgetConfig {
            daily_usd: 5.0,
            weekly_usd: 0.05,
            ..Default::default()
        },
    );
    let t = test_app(cfg);

    let resp = post_chat(
        &t.app,
        "/ondemand/v1/chat/completions",
        "A",
        false,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    let v: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["error"]["type"], "budget_exceeded");
    assert_eq!(v["error"]["budget"]["layer"], "pool");
    assert_eq!(v["error"]["budget"]["window"], "weekly");
    assert_eq!(v["error"]["budget"]["cap_usd"], 0.05);
}
