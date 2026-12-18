//! Axum routes, thin handlers, observation endpoints, caller resolution,
//! request validation, and the candidate-set builder.

use super::attempt::{budget_error, try_candidates, AttemptErr};
use super::{req_hdr, AppState, Runtime, METRICS_CONTENT_TYPE};
use crate::config::{CallerIdentity, CallerMap};
use crate::metrics;
use crate::quota;
use crate::registry::{Group, Model};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use std::time::Instant;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(chat_base))
        .route("/local/v1/chat/completions", post(chat_local))
        .route("/ondemand/v1/chat/completions", post(chat_ondemand))
        .route("/{profile}/v1/chat/completions", post(chat_profile))
        .route(
            "/{profile}/{pool}/v1/chat/completions",
            post(chat_profile_pool),
        )
        .route("/v1/messages", post(messages_base))
        .route("/local/v1/messages", post(messages_local))
        .route("/ondemand/v1/messages", post(messages_ondemand))
        .route("/{profile}/v1/messages", post(messages_profile))
        .route("/{profile}/{pool}/v1/messages", post(messages_profile_pool))
        .route("/v1/models", get(models_base))
        .route("/local/v1/models", get(models_local))
        .route("/ondemand/v1/models", get(models_ondemand))
        .route("/{profile}/v1/models", get(models_profile))
        .route("/{profile}/{pool}/v1/models", get(models_profile_pool))
        .route("/status.json", get(status))
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics_scrape))
        // E10a web shell — static assets, admin setup/login, session API
        .route("/", get(crate::web::index))
        .route("/app.js", get(crate::web::app_js))
        .route("/style.css", get(crate::web::style_css))
        .route(
            "/api/setup",
            get(crate::web::api_setup).post(crate::web::api_setup_create),
        )
        .route("/api/login", post(crate::web::api_login))
        .route("/api/session", get(crate::web::api_session))
        .route("/api/overview", get(crate::web::api_overview))
        .route("/api/logout", post(crate::web::api_logout))
        .route(
            "/api/tokens",
            get(crate::web::api_tokens).post(crate::web::api_tokens_create),
        )
        .route("/api/tokens/revoke", post(crate::web::api_tokens_revoke))
        // E10c overlay management (session-gated; writes same-origin)
        .route("/api/models", get(crate::web::api_models))
        .route("/api/models/state", post(crate::web::api_models_state))
        .route("/api/models/add", post(crate::web::api_models_add))
        .route("/api/models/remove", post(crate::web::api_models_remove))
        .route("/api/quota/override", post(crate::web::api_quota_override))
        .route(
            "/api/budget",
            get(crate::web::api_budget).post(crate::web::api_budget_set),
        )
        .with_state(state)
}

// ─────────────────────────── thin handlers ───────────────────────────

async fn chat_base(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    handle_chat(st, "default", "quota", &headers, body, Wire::OpenAi).await
}
async fn chat_local(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    handle_chat(st, "default", "local", &headers, body, Wire::OpenAi).await
}
async fn chat_ondemand(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    handle_chat(st, "default", "ondemand", &headers, body, Wire::OpenAi).await
}
async fn chat_profile(
    State(st): State<AppState>,
    Path(profile): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = path_profile_guard(&profile) {
        return resp;
    }
    handle_chat(st, &profile, "quota", &headers, body, Wire::OpenAi).await
}
async fn chat_profile_pool(
    State(st): State<AppState>,
    Path((profile, pool)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = path_profile_guard(&profile) {
        return resp;
    }
    handle_chat(st, &profile, &pool, &headers, body, Wire::OpenAi).await
}

async fn messages_base(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    handle_chat(st, "default", "quota", &headers, body, Wire::Anthropic).await
}
async fn messages_local(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    handle_chat(st, "default", "local", &headers, body, Wire::Anthropic).await
}
async fn messages_ondemand(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_chat(st, "default", "ondemand", &headers, body, Wire::Anthropic).await
}
async fn messages_profile(
    State(st): State<AppState>,
    Path(profile): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = path_profile_guard(&profile) {
        return resp;
    }
    handle_chat(st, &profile, "quota", &headers, body, Wire::Anthropic).await
}
async fn messages_profile_pool(
    State(st): State<AppState>,
    Path((profile, pool)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = path_profile_guard(&profile) {
        return resp;
    }
    handle_chat(st, &profile, &pool, &headers, body, Wire::Anthropic).await
}

async fn models_base(State(st): State<AppState>, headers: HeaderMap) -> Response {
    list_models(st, "default", "quota", &headers).await
}
async fn models_local(State(st): State<AppState>, headers: HeaderMap) -> Response {
    list_models(st, "default", "local", &headers).await
}
async fn models_ondemand(State(st): State<AppState>, headers: HeaderMap) -> Response {
    list_models(st, "default", "ondemand", &headers).await
}
async fn models_profile(
    State(st): State<AppState>,
    Path(profile): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = path_profile_guard(&profile) {
        return resp;
    }
    list_models(st, &profile, "quota", &headers).await
}
async fn models_profile_pool(
    State(st): State<AppState>,
    Path((profile, pool)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = path_profile_guard(&profile) {
        return resp;
    }
    list_models(st, &profile, &pool, &headers).await
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

/// F12: observation endpoints (status/metrics/model listings) honor
/// caller auth whenever completions do — operational detail (callers,
/// upstreams, spend) is not open in auth-required mode.
fn obs_auth(st: &AppState, headers: &HeaderMap) -> Option<Response> {
    let rt = st.runtime();
    if !rt.cfg.auth.require {
        return None;
    }
    match resolve_caller(&rt.callers, &st.tokens, headers) {
        Ok(_) => None,
        Err(CallerErr::Unauthorized(msg)) => Some(api_error(401, "unauthorized", msg)),
        Err(CallerErr::BudgetExhausted { retry_after_secs }) => Some(api_error_with(
            429,
            "arouter_token_budget",
            "token daily budget exhausted".into(),
            &[(header::RETRY_AFTER, retry_after_secs.to_string())],
        )),
    }
}

async fn status(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(resp) = obs_auth(&st, &headers) {
        return resp;
    }
    let rt = st.runtime();
    let reg = &rt.registry;
    let snap = st.usage.snapshot();
    let health: serde_json::Map<String, serde_json::Value> = st
        .health
        .snapshot()
        .into_iter()
        .map(|(id, s)| {
            (
                id,
                serde_json::json!({
                    "state": format!("{:?}", s.state).to_lowercase(),
                    "secs_left": s.secs_left,
                    "samples_1h": s.samples_1h,
                    "fail_ratio_1h": (s.fail_ratio_1h * 100.0).round() / 100.0,
                }),
            )
        })
        .collect();
    let mut root = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": st.started.elapsed().as_secs(),
        "bind": rt.cfg.server.bind,
        "auth_required": rt.cfg.auth.require,
        "pools": crate::config::POOLS,
        "profiles": reg
            .profiles
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::json!({ "description": v.description })))
            .collect::<serde_json::Map<String, serde_json::Value>>(),
        "models": reg
            .models
            .iter()
            .map(|m| serde_json::json!({
                "id": m.id,
                "grade": reg.ladder.token(m.grade_rank),
                "pools": m.pools,
                "base_url": m.base_url,
                "weight": m.weight,
                "profiles": m.profiles,
                "provenance": m.provenance,
            }))
            .collect::<Vec<_>>(),
        "health": health,
    });
    // E3b: quota — panel windows + computed availability (per-provider
    // staleness: the newest signal wins).
    let q = st.quota.current();
    let now = crate::quota::unix_now();
    // panel key → source name: engine/harvest write under the registry
    // prefix, legacy snapshots under panel names — try both, then the
    // explicit map in reverse (zai → "z.ai").
    let source_for = |panel: &str| -> Option<String> {
        rt.quota_sources.get(panel).cloned().or_else(|| {
            rt.provider_map
                .explicit
                .iter()
                .find(|(_, p)| p == &panel)
                .and_then(|(prefix, _)| rt.quota_sources.get(prefix).cloned())
        })
    };
    let providers: serde_json::Map<String, serde_json::Value> = q
        .providers
        .iter()
        .map(|(panel, ps)| {
            let avail =
                crate::quota::provider_availability(Some(ps), q.provider_stale(ps, now), now);
            (
                panel.clone(),
                serde_json::json!({
                    "stale": ps.stale,
                    "error": ps.error,
                    "source": source_for(panel),
                    "updated_unix": ps.updated_unix,
                    "availability": (avail.score * 1000.0).round() / 1000.0,
                    "notes": avail.notes,
                    "windows": ps.windows.iter().map(|w| serde_json::json!({
                        "label": w.label,
                        "pct": (w.pct * 1000.0).round() / 1000.0,
                        "reset_in_secs": w.reset_unix.map(|t| t.saturating_sub(now)),
                    })).collect::<Vec<_>>(),
                    "balance": ps.balance.as_ref().map(|b| serde_json::json!({
                        "available": b.available,
                        "infos": b.infos.iter().map(|i| serde_json::json!({
                            "currency": i.currency,
                            "total": i.total,
                            "granted": i.granted,
                            "topped_up": i.topped_up,
                        })).collect::<Vec<_>>(),
                    })),
                }),
            )
        })
        .collect();
    if let Some(root_obj) = root.as_object_mut() {
        root_obj.insert(
            "overlay".into(),
            serde_json::json!({
                "file": crate::overlay::path_for(&st.overlay_dir).display().to_string(),
                "disabled": rt.overlay.disabled,
                "errors": rt.overlay.errors,
            }),
        );
        // Task-route activation state (plan §Runtime integration): what
        // is activated, from which file, and why routes may be missing.
        // Load errors also appear in overlay.errors — duplicated here so
        // ranking diagnostics are visible in one place.
        root_obj.insert(
            "task_routes".into(),
            serde_json::json!({
                "enabled": rt.cfg.ranking.task_routes,
                "rankings_file": if rt.cfg.ranking.task_routes {
                    std::path::Path::new(&rt.cfg.server.state_dir)
                        .join("rankings.auto.json")
                        .display()
                        .to_string()
                } else {
                    String::new()
                },
                "routes": rt.task_routes.routes().map(|((use_case, policy), entry)| {
                    serde_json::json!({
                        "id": format!("arouter-{use_case}-{policy}"),
                        "pool": entry.pool.as_str(),
                        "models": entry.model_ids,
                    })
                }).collect::<Vec<_>>(),
                "errors": rt
                    .overlay
                    .errors
                    .iter()
                    .filter(|e| e.starts_with("ranking:"))
                    .cloned()
                    .collect::<Vec<_>>(),
            }),
        );
        root_obj.insert(
            "quota".into(),
            serde_json::json!({
                "fetched_unix": q.fetched_unix,
                "stale": q.is_stale(now),
                "providers": providers,
                // explicit aliases (config `[quota].provider_map`,
                // legacy `[quota_watcher]`); the monitor uses them to
                // attach models to quota panels
                "provider_map": rt.provider_map.explicit,
            }),
        );
    }
    if let (Some(root_obj), Some(snap_obj)) = (root.as_object_mut(), snap.as_object()) {
        for (k, v) in snap_obj {
            root_obj.insert(k.clone(), v.clone());
        }
    }
    // E8: local-engine residency snapshot (monitor + debugging)
    {
        let l = st.local.current();
        if let Some(root_obj) = root.as_object_mut() {
            root_obj.insert(
                "local_engines".into(),
                serde_json::json!({
                    "fetched_unix": l.fetched_unix,
                    "stale": l.stale,
                    "engines": l.engines.iter().map(|e| serde_json::json!({
                        "url": e.url,
                        "kind": e.kind.as_str(),
                        "busy": e.busy,
                        "loaded": e.loaded.iter().map(|(name, lm)| (
                            name.clone(),
                            serde_json::json!({
                                "size_vram": lm.size_vram,
                                "expires_unix": lm.expires_unix,
                            })
                        )).collect::<serde_json::Map<String, serde_json::Value>>(),
                    })).collect::<Vec<_>>(),
                }),
            );
        }
    }
    Json(root).into_response()
}

async fn metrics_scrape(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(resp) = obs_auth(&st, &headers) {
        return resp;
    }
    let rt = st.runtime();
    let m = &st.metrics;
    m.gauge_set(
        metrics::N_BUILD_INFO,
        metrics::H_BUILD_INFO,
        &[("version", env!("CARGO_PKG_VERSION").to_string())],
        1.0,
    );
    m.gauge_set(
        metrics::N_UPTIME,
        metrics::H_UPTIME,
        &[],
        st.started.elapsed().as_secs_f64(),
    );
    let reg = &rt.registry;
    let mut profiles: Vec<&str> = vec!["default"];
    profiles.extend(reg.profiles.keys().map(|s| s.as_str()));
    for p in profiles {
        for pool in crate::config::POOLS {
            for rank in 0..reg.ladder.grades.len() {
                m.gauge_set(
                    metrics::N_MODELS,
                    metrics::H_MODELS,
                    &[
                        ("profile", p.to_string()),
                        ("pool", pool.to_string()),
                        ("grade", reg.ladder.token(rank).to_string()),
                    ],
                    reg.count_exact(p, pool, rank) as f64,
                );
            }
        }
    }
    // Replace the snapshot family so removed/disabled routes do not leave
    // stale candidate counts behind after a runtime reload.
    m.gauge_replace(
        metrics::N_TASK_ROUTES,
        metrics::H_TASK_ROUTES,
        rt.task_routes.routes().map(|((use_case, policy), entry)| {
            (
                vec![
                    ("use_case", use_case.to_string()),
                    ("policy", policy.to_string()),
                    ("pool", entry.pool.as_str().to_string()),
                ],
                entry.model_ids.len() as f64,
            )
        }),
    );
    // E3: quota gauges — window pct per provider + staleness.
    let q = st.quota.current();
    for (panel, ps) in &q.providers {
        for w in &ps.windows {
            m.gauge_set(
                metrics::N_QUOTA_WINDOW,
                metrics::H_QUOTA_WINDOW,
                &[("provider", panel.clone()), ("window", w.label.clone())],
                w.pct,
            );
        }
        m.gauge_set(
            metrics::N_QUOTA_STALE,
            metrics::H_QUOTA_STALE,
            &[("provider", panel.clone())],
            f64::from(u8::from(ps.stale)),
        );
        let now = quota::unix_now();
        let secs = quota::draining(Some(ps), now)
            .map(|w| (w.reset_unix.unwrap_or(now).saturating_sub(now)) as f64)
            .unwrap_or(-1.0);
        m.gauge_set(
            metrics::N_QUOTA_DRAIN_RESET,
            metrics::H_QUOTA_DRAIN_RESET,
            &[("provider", panel.clone())],
            secs,
        );
        if let Some(balance) = &ps.balance {
            m.gauge_set(
                metrics::N_PROVIDER_BALANCE_AVAILABLE,
                metrics::H_PROVIDER_BALANCE_AVAILABLE,
                &[("provider", panel.clone())],
                f64::from(u8::from(balance.available)),
            );
            for info in &balance.infos {
                let labels = [
                    ("provider", panel.clone()),
                    ("currency", info.currency.clone()),
                ];
                m.gauge_set(
                    metrics::N_PROVIDER_BALANCE,
                    metrics::H_PROVIDER_BALANCE,
                    &labels,
                    info.total,
                );
                m.gauge_set(
                    metrics::N_PROVIDER_BALANCE_GRANTED,
                    metrics::H_PROVIDER_BALANCE_GRANTED,
                    &labels,
                    info.granted,
                );
                m.gauge_set(
                    metrics::N_PROVIDER_BALANCE_TOPPED_UP,
                    metrics::H_PROVIDER_BALANCE_TOPPED_UP,
                    &labels,
                    info.topped_up,
                );
            }
            if let Some(updated) = ps.updated_unix {
                m.gauge_set(
                    metrics::N_PROVIDER_BALANCE_TIMESTAMP,
                    metrics::H_PROVIDER_BALANCE_TIMESTAMP,
                    &[("provider", panel.clone())],
                    updated as f64,
                );
            }
        }
    }
    // Quota-panel mapping: the dashboard can join registry provider
    // prefixes (`or`, `zai`, `deepseek`) to aitop panel names (`openrouter`,
    // `z.ai`, ...) instead of guessing in PromQL.
    let mut quota_providers = rt.provider_map.explicit.clone();
    for model in &reg.models {
        let prefix = model.id.split('/').next().unwrap_or(&model.id);
        if quota_providers.contains_key(prefix) {
            continue;
        }
        if let Some(ps) = rt.provider_map.resolve(prefix, &q.providers) {
            quota_providers.insert(prefix.to_string(), ps.panel.clone());
        }
    }
    for (provider, panel) in quota_providers {
        m.gauge_set(
            metrics::N_QUOTA_PROVIDER_INFO,
            metrics::H_QUOTA_PROVIDER_INFO,
            &[("provider", provider), ("quota_provider", panel)],
            1.0,
        );
    }
    // Health is computed from in-memory state, so exposing it at scrape
    // time keeps the metric families bounded to models in the registry.
    let health = st.health.snapshot();
    for model in &reg.models {
        let snap = health.get(&model.id);
        let state = match snap.map(|s| s.state) {
            Some(crate::health::HealthState::Cooldown) => 1.0,
            Some(crate::health::HealthState::CircuitOpen) => 2.0,
            _ => 0.0,
        };
        let cooldown = snap
            .filter(|s| s.state.excluded())
            .map(|s| s.secs_left as f64)
            .unwrap_or(0.0);
        let fail_ratio = snap.map(|s| s.fail_ratio_1h).unwrap_or(0.0);
        m.gauge_set(
            metrics::N_MODEL_HEALTH,
            metrics::H_MODEL_HEALTH,
            &[("model", model.id.clone())],
            state,
        );
        m.gauge_set(
            metrics::N_MODEL_COOLDOWN,
            metrics::H_MODEL_COOLDOWN,
            &[("model", model.id.clone())],
            cooldown,
        );
        m.gauge_set(
            metrics::N_MODEL_FAIL_RATIO,
            metrics::H_MODEL_FAIL_RATIO,
            &[("model", model.id.clone())],
            fail_ratio,
        );
    }
    ([(header::CONTENT_TYPE, METRICS_CONTENT_TYPE)], m.render()).into_response()
}

// ───────────────────────────── core proxy ─────────────────────────────

/// Profiles in the URL path may not use reserved names (`default` is the
/// base path; `local`/`ondemand` are pool paths).
fn path_profile_guard(profile: &str) -> Option<Response> {
    crate::config::RESERVED_PROFILES
        .contains(&profile)
        .then(|| {
            api_error(
                404,
                "reserved_profile",
                format!("{profile:?} is reserved; use the base paths"),
            )
        })
}

/// Extract the bearer token from `Authorization: Bearer …` or `X-Api-Key`.
pub(crate) fn bearer_of(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let tok = v
            .strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
            .map(str::trim);
        if let Some(t) = tok.filter(|t| !t.is_empty()) {
            return Some(t.to_string());
        }
    }
    headers
        .get(&req_hdr::API_KEY)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from)
}

fn hdr_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

/// Why a request's caller resolution failed.
#[derive(Debug)]
pub enum CallerErr {
    /// 401 — missing/unknown credentials.
    Unauthorized(String),
    /// 429 — the token's daily budget is spent; retry at UTC midnight.
    BudgetExhausted { retry_after_secs: u64 },
}

/// Resolve the caller identity for a request (see docs/architecture.md
/// §Callers): `ark_…` tokens (E10b, dynamic store) take precedence over
/// static `[[callers]]` keys; open mode falls back to
/// `X-Arouter-User`/`X-Arouter-Project` headers, else anonymous.
/// Token requests also yield the scopes that narrow candidate
/// selection (intersected BEFORE the grade sort, like pools).
fn resolve_caller(
    callers: &CallerMap,
    tokens: &crate::tokens::TokenStore,
    headers: &HeaderMap,
) -> Result<(CallerIdentity, Option<crate::tokens::Scopes>), CallerErr> {
    let bearer = bearer_of(headers);
    if let Some(tok) = bearer
        .as_deref()
        .filter(|t| t.starts_with(crate::tokens::PREFIX))
    {
        return match tokens.authenticate(tok) {
            Ok(auth) => Ok((
                CallerIdentity {
                    name: format!("{}{}", crate::tokens::CALLER_PREFIX, auth.name),
                    project: None,
                },
                Some(auth.scopes),
            )),
            Err(crate::tokens::AuthError::BudgetExhausted) => Err(CallerErr::BudgetExhausted {
                retry_after_secs: crate::tokens::secs_to_utc_midnight(crate::tokens::unix_now()),
            }),
            Err(crate::tokens::AuthError::Unknown) => Err(CallerErr::Unauthorized(
                "unknown or revoked api token".into(),
            )),
        };
    }
    callers
        .resolve(
            bearer.as_deref(),
            hdr_str(headers, &req_hdr::USER),
            hdr_str(headers, &req_hdr::PROJECT),
        )
        .map(|c| (c, None))
        .map_err(CallerErr::Unauthorized)
}

/// Everything a candidate-set build needs that is fixed for the request.
struct CandidateQuery<'a> {
    profile: &'a str,
    /// The pool the request originally landed in; group member lists are
    /// attempted there, fallback pools use the fallback list.
    origin_pool: &'a str,
    group: Option<(&'a Group, crate::grades::GradeRequest)>,
    req: &'a crate::grades::GradeRequest,
    direct_model: Option<&'a Model>,
    /// Activated task-route model ids in policy order (plan §Runtime
    /// integration). Presence replaces grade/group candidate ordering;
    /// every downstream filter still applies unchanged.
    task_order: Option<&'a [String]>,
    scopes: Option<&'a crate::tokens::Scopes>,
    required: crate::capabilities::Capabilities,
    est: &'a quota::RequestEstimate,
}

/// Ordered + pre-quota candidate lists for one pool. `pre` keeps every
/// health-ok candidate (even quota-exhausted) so a 429 can quote a
/// reset-aware Retry-After; `ordered` is the failover walk.
struct CandidateSet<'a> {
    ordered: Vec<&'a Model>,
    pre: Vec<&'a Model>,
}

impl<'a> CandidateSet<'a> {
    /// Apply the full filter chain — scopes → health → context →
    /// capabilities → quota — then policy ordering and local residency
    /// boosts. Every exclusion reason is logged when the result is empty.
    fn build(
        st: &AppState,
        rt: &'a Runtime,
        caller: &CallerIdentity,
        q: &CandidateQuery<'a>,
        pool: &str,
        qstate: &quota::QuotaState,
    ) -> Self {
        let reg = &rt.registry;
        let mut considered = if let Some(order) = q.task_order {
            // Task route: the activated policy order IS the candidate list.
            // Pool membership and profile visibility are hard gates (an
            // entry whose model left the pool/profile is skipped, not
            // re-ordered); every later filter (scopes/health/context/
            // capabilities/quota) applies exactly as for grade routing.
            order
                .iter()
                .filter_map(|id| reg.models.iter().find(|m| &m.id == id))
                .filter(|m| m.pools.iter().any(|p| p.as_str() == pool))
                .filter(|m| reg.visible(m, q.profile))
                .collect()
        } else {
            match &q.group {
                Some((g, greq)) if pool == q.origin_pool => {
                    reg.group_attempt_list(q.profile, g, greq)
                }
                Some((g, greq)) => reg.group_fallback_list(q.profile, g, greq, pool),
                None => reg.attempt_list(q.profile, pool, q.req),
            }
        };
        if let Some(target) = q.direct_model {
            considered.retain(|m| m.id == target.id);
        }
        // Capability filtering applies to the automatic routing path only.
        // An explicit exact-id pin is "use THIS model": forward and let the
        // upstream produce its natural error if the request doesn't fit.
        let enforce_caps = q.direct_model.is_none();
        let supports_req =
            |m: &Model| !enforce_caps || crate::capabilities::supports(m.capabilities, q.required);
        // E10b: token scopes intersect the candidate set BEFORE any
        // ordering (grade sort included) — an out-of-scope model is
        // dropped, never deprioritized, mirroring the pool boundary.
        let scope_ok = |m: &Model| -> bool {
            let Some(sc) = q.scopes else {
                return true;
            };
            if let Some(pools) = &sc.pools {
                if !m
                    .pools
                    .iter()
                    .any(|p| pools.iter().any(|s| s == p.as_str()))
                {
                    return false;
                }
            }
            if let Some(grades) = &sc.grades {
                let g = reg.ladder.token(m.grade_rank);
                if !grades.iter().any(|a| a == g) {
                    return false;
                }
            }
            true
        };
        let effective_ranks: std::collections::BTreeMap<&str, usize> =
            if let Some(order) = q.task_order {
                // policy position = rank: quota ordering then refines WITHIN
                // the policy order, never across it
                order
                    .iter()
                    .enumerate()
                    .map(|(position, id)| (id.as_str(), position))
                    .collect()
            } else {
                reg.models
                    .iter()
                    .enumerate()
                    .filter_map(|(i, m)| match &q.group {
                        Some((g, _)) => reg.group_rank(g, i).map(|rank| (m.id.as_str(), rank)),
                        None => Some((m.id.as_str(), m.grade_rank)),
                    })
                    .collect()
            };
        let rank = |m: &Model| {
            effective_ranks
                .get(m.id.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        };
        let scope_excluded: Vec<String> = considered
            .iter()
            .filter(|m| !scope_ok(m))
            .map(|m| m.id.clone())
            .collect();
        let scoped: Vec<&Model> = considered.into_iter().filter(|m| scope_ok(m)).collect();
        let considered_count = scope_excluded.len() + scoped.len();
        let health_excluded: Vec<String> = scoped
            .iter()
            .filter(|m| st.health.is_excluded(&m.id))
            .map(|m| m.id.clone())
            .collect();
        let healthy: Vec<&Model> = scoped
            .into_iter()
            .filter(|m| !st.health.is_excluded(&m.id))
            .collect();
        let context_excluded: Vec<String> = healthy
            .iter()
            .filter(|m| !quota::context_fits(m, q.est))
            .map(|m| m.id.clone())
            .collect();
        let capability_excluded: Vec<String> = healthy
            .iter()
            .filter(|m| !supports_req(m))
            .map(|m| m.id.clone())
            .collect();
        let pre: Vec<&Model> = healthy
            .into_iter()
            .filter(|m| supports_req(m))
            .filter(|m| quota::context_fits(m, q.est))
            .collect();
        // F11: preference resolved ONCE per request — profile overlay
        // beats pool default; every recognized value maps to an ordering.
        let mode = match reg.preference_for(q.profile, pool) {
            crate::config::Preference::Cheapest if pool == "ondemand" => quota::OrderMode::Cheapest,
            crate::config::Preference::Fastest => quota::OrderMode::Fastest,
            _ => quota::OrderMode::QuotaPool,
        };
        let ordered_by_policy = quota::order_candidates_by_rank(
            qstate,
            &st.health,
            &rt.provider_map,
            mode,
            q.est,
            pre.clone(),
            rank,
        );
        let quota_excluded: Vec<String> = ordered_by_policy
            .iter()
            .filter(|m| pool != "local" && !quota::model_available(qstate, &rt.provider_map, m))
            .map(|m| m.id.clone())
            .collect();
        let ordered: Vec<&Model> = ordered_by_policy
            .into_iter()
            // Local models do not consume provider subscription quota. A
            // local engine may share its provider prefix with a quota model;
            // an exhausted subscription window must not block local fallback.
            .filter(|m| pool == "local" || quota::model_available(qstate, &rt.provider_map, m))
            .collect();
        // E8: residency boost (loaded local models float within their
        // grade), then warm-cache stickiness for the local pool.
        let mut ordered =
            crate::localeng::boost_residency_by_rank(ordered, &st.local.current(), rank);
        if pool == "local" {
            ordered =
                crate::localeng::boost_sticky_by_rank(ordered, &st.sticky, &caller.name, rank);
        }
        if ordered.is_empty() && !quota_excluded.is_empty() {
            st.metrics
                .record_limit("pool_exhausted", "provider", "unknown");
            tracing::warn!(event = "arouter_limit", reason = "pool_exhausted", pool, models = ?quota_excluded, "quota excluded every eligible candidate");
        }
        if ordered.is_empty() {
            let pool_models: Vec<String> = reg
                .models
                .iter()
                .filter(|m| m.pools.iter().any(|p| p.as_str() == pool))
                .map(|m| format!("{}@{}", m.id, reg.ladder.token(m.grade_rank)))
                .collect();
            tracing::info!(
                candidate_pool = pool,
                caller = %caller.name,
                considered = considered_count,
                pool_models = ?pool_models,
                scope_excluded = ?scope_excluded,
                health_excluded = ?health_excluded,
                context_excluded = ?context_excluded,
                quota_excluded = ?quota_excluded,
                capability_excluded = ?capability_excluded,
                required_capabilities = ?q.required.names(),
                "no eligible candidates in pool"
            );
        }
        CandidateSet { ordered, pre }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_chat(
    st: AppState,
    profile: &str,
    pool: &str,
    headers: &HeaderMap,
    body: Bytes,
    wire: Wire,
) -> Response {
    handle_chat_restricted(st, profile, pool, headers, body, wire, None).await
}

/// `forced_restriction` is a test seam for the T8 restricted branch:
/// production call sites always pass `None` and the real two-stage
/// exemption decision (stage 0 pre-echo, stage 1 whole-route locality)
/// runs instead; unit tests inject a restriction to exercise dispatch
/// enforcement directly.
#[allow(clippy::too_many_arguments)]
async fn handle_chat_restricted(
    st: AppState,
    profile: &str,
    pool: &str,
    headers: &HeaderMap,
    body: Bytes,
    wire: Wire,
    forced_restriction: Option<crate::security::Restriction>,
) -> Response {
    let t0 = Instant::now();
    let _in_flight = st.metrics.in_flight();
    // review F6: one snapshot for the whole request — reloads swap the
    // Arc under us, this request still finishes on the config it saw
    let rt = st.runtime();
    let (caller, tok_scopes) = match resolve_caller(&rt.callers, &st.tokens, headers) {
        Ok(c) => c,
        Err(CallerErr::Unauthorized(msg)) => return wire_error(wire, 401, "unauthorized", msg),
        Err(CallerErr::BudgetExhausted { retry_after_secs }) => {
            st.metrics.record_limit("token_denied", "token", "daily");
            tracing::warn!(
                event = "arouter_limit",
                reason = "token_denied",
                retry_after_secs,
                "token daily budget exhausted"
            );
            let mut r = wire_error(
                wire,
                429,
                "arouter_token_budget",
                "token daily budget exhausted (resets at UTC midnight)".into(),
            );
            if let Ok(v) = header::HeaderValue::from_str(&retry_after_secs.to_string()) {
                r.headers_mut().insert(header::RETRY_AFTER, v);
            }
            return r;
        }
    };
    if !crate::config::POOLS.contains(&pool) {
        return wire_error(
            wire,
            404,
            "unknown_pool",
            format!("{pool:?} (valid: {:?})", crate::config::POOLS),
        );
    }
    let reg = rt.registry.clone();
    if profile != "default" && !reg.profiles.contains_key(profile) {
        let known: Vec<&str> = reg.profiles.keys().map(|s| s.as_str()).collect();
        return wire_error(
            wire,
            404,
            "unknown_profile",
            format!("{profile:?} (configured: {known:?})"),
        );
    }

    let mut payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return wire_error(wire, 400, "invalid_json", format!("request body: {e}")),
    };
    // Inspect the original wire payload using this request's immutable
    // config snapshot, before conversion, routing, tracing or forwarding.
    // T9: scan duration and blocked reasons are recorded here — after the
    // verdict is chosen, so a metrics failure can never change routing.
    let scan_t0 = Instant::now();
    let (inspected, verdict) =
        match crate::security::worker::inspect(payload, rt.cfg.security.clone()).await {
            Ok(result) => result,
            Err(failure) => {
                st.metrics
                    .record_security_scan(scan_t0.elapsed().as_secs_f64());
                // T9: admission saturation is transient (503); a deadline
                // or worker failure is an inspection failure (400) — a
                // pathological payload must never be reported as a
                // retryable overload.
                match failure {
                    crate::security::worker::ScanFailure::Overloaded => {
                        st.metrics.record_security_blocked("scan_overload");
                        return crate::security::policy::overload_error(wire == Wire::Anthropic);
                    }
                    crate::security::worker::ScanFailure::Deadline
                    | crate::security::worker::ScanFailure::WorkerFailed => {
                        let cause = match failure {
                            crate::security::worker::ScanFailure::WorkerFailed => {
                                crate::security::scanner::IncompleteCause::WorkerFailed
                            }
                            _ => crate::security::scanner::IncompleteCause::Deadline,
                        };
                        st.metrics.record_security_blocked("inspection_incomplete");
                        tracing::warn!(
                            event = "arouter_security_blocked",
                            reason = "inspection_incomplete",
                            cause = cause.as_str(),
                            "request blocked: secret inspection did not complete"
                        );
                        return crate::security::policy::incomplete_error(wire == Wire::Anthropic);
                    }
                }
            }
        };
    if rt.cfg.security.enabled {
        st.metrics
            .record_security_scan(scan_t0.elapsed().as_secs_f64());
    }
    payload = inspected;
    // T8/T10: two-stage gate. Stage 0 (here, before conversion, routing,
    // tracing or forwarding — nothing payload-derived has been echoed
    // yet): incomplete inspections and non-exemptable detections reject
    // immediately. A detection can only be deferred toward the exemption
    // decision when the request explicitly addressed the local pool, a
    // trusted engine exists, block_local is off, and the model selector
    // carries no credential of its own — the model string is echoed by
    // routing errors (unknown grade/task/scope, exhaustion detail), so
    // it is checked directly here, independent of where the scanner's
    // FIRST hit landed (map order can put `messages` before `model`).
    let detected_pending = if forced_restriction.is_some() {
        // test seam: skip the (fail-closed) policy stages entirely
        false
    } else {
        match &verdict {
            crate::security::scanner::Verdict::Incomplete { cause } => {
                st.metrics.record_security_blocked("inspection_incomplete");
                tracing::warn!(
                    event = "arouter_security_blocked",
                    reason = "inspection_incomplete",
                    cause = cause.as_str(),
                    "request blocked: secret inspection did not complete"
                );
                return crate::security::policy::incomplete_error(wire == Wire::Anthropic);
            }
            crate::security::scanner::Verdict::Clean => false,
            crate::security::scanner::Verdict::Detected {
                category,
                location,
                matched_text,
            } => {
                // `redact` strategy: the scan worker already replaced
                // every match with [REDACTED] in `payload`, so the
                // sanitized request simply flows on — no rejection, no
                // trusted-local restriction, the credential never leaves
                // the process. Record and continue.
                if rt.cfg.security.strategy.is_redact() {
                    st.metrics.record_security_redacted(category.as_str());
                    tracing::warn!(
                        event = "arouter_security_redacted",
                        reason = category.as_str(),
                        location = %location,
                        matched_text = st.debug_secret_logs.then_some(matched_text.as_str()),
                        "request secret redacted before forwarding"
                    );
                    false
                } else {
                    let model_clean = payload
                        .get("model")
                        .map(|v| {
                            crate::security::scanner::scan(
                                v,
                                &rt.cfg.security,
                                crate::security::scanner::Limits::from_config(&rt.cfg.security),
                            ) == crate::security::scanner::Verdict::Clean
                        })
                        .unwrap_or(false);
                    let exemptable = pool == "local"
                        && !rt.cfg.security.block_local
                        && rt.cfg.local_engines.engines.iter().any(|e| e.trusted)
                        && model_clean
                        && location != "model";
                    if exemptable {
                        true
                    } else {
                        st.metrics.record_security_blocked(category.as_str());
                        tracing::warn!(
                            event = "arouter_security_blocked",
                            reason = category.as_str(),
                            location = %location,
                            matched_text = st.debug_secret_logs.then_some(matched_text.as_str()),
                            "request blocked by secret detection"
                        );
                        return crate::security::policy::secret_detected_error(
                            wire == Wire::Anthropic,
                        );
                    }
                }
            }
        }
    };
    // E7: anthropic-wire clients get translated in, translated back out;
    // routing/quota/budget/health all operate on the openai payload.
    if wire == Wire::Anthropic {
        payload = match crate::translate::anthropic_to_openai(&payload) {
            Ok(v) => v,
            Err(e) => return wire_error(wire, 400, "invalid_request", e),
        };
    }
    let raw_model = payload
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // F13 routing groups (`[[groups]]`): `model: "arouter-subscription-A+"`
    // pins a grade inside the group; the bare id `"arouter-subscription"`
    // delegates to the whole ladder. Group ids may contain `-`, so match
    // by exact id first, then `{id}-{grade}`. No group match → the legacy
    // surface: a plain grade token on the path pool.
    // Task routes (plan §Runtime integration): `arouter-<use-case>-<policy>`
    // resolves through the ACTIVATED ranking table. The namespace is
    // reserved and parsed BEFORE group matching (a group id like
    // `arouter-security` must not shadow `arouter-security-investigation-best`
    // with a 400), and before direct/grade matching. Unknown routes fail
    // closed like unknown grades.
    let task_entry = match crate::ranking::schema::TaskRoute::parse(&raw_model) {
        Some(route) => match rt.task_routes.resolve(&route) {
            Some(entry) => Some((route, entry)),
            None => {
                return wire_error(
                    wire,
                    404,
                    "unknown_task_route",
                    format!(
                        "model {raw_model:?}: no activated ranking route \
                         (enable ranking.task_routes and publish rankings.auto.json)"
                    ),
                )
            }
        },
        None => None,
    };
    let group_sel: Option<(&crate::registry::Group, crate::grades::GradeRequest)> =
        if task_entry.is_some() {
            None
        } else {
            let mut found = None;
            for g in &reg.groups {
                if raw_model == g.id {
                    found = Some((g, g.ladder.whole_ladder_request()));
                    break;
                }
                if let Some(gp) = raw_model.strip_prefix(&format!("{}-", g.id)) {
                    match g.ladder.parse_request(gp) {
                        Some(r) => found = Some((g, r)),
                        None => {
                            return wire_error(
                                wire,
                                400,
                                "unknown_grade",
                                format!(
                                    "model {raw_model:?}: {gp:?} is not a grade of group {} ({})",
                                    g.id,
                                    g.ladder.list()
                                ),
                            )
                        }
                    }
                    break;
                }
            }
            found
        };
    // Exact upstream ids are also accepted as a model selector. This is
    // useful for callers that explicitly want a provider such as
    // `codex/gpt-6-astra`; it still goes through the same pool, profile,
    // quota, health, context, and budget gates as grade/group routing.
    let direct_model = if group_sel.is_none() && task_entry.is_none() {
        reg.direct_model(&raw_model)
    } else {
        None
    };
    let pool: &str = match (&task_entry, &group_sel) {
        // the activated route's pool is authoritative, like a group's
        (Some((_, entry)), _) => entry.pool.as_str(),
        (_, Some((g, _))) => g.pool.unwrap_or(crate::config::Pool::Quota).as_str(),
        _ => pool,
    };
    let req = match &group_sel {
        Some((_, greq)) => *greq,
        None if direct_model.is_some() => crate::grades::GradeRequest {
            ceiling: direct_model.unwrap().grade_rank,
            floor: Some(direct_model.unwrap().grade_rank),
            whole_ladder: false,
        },
        // task routes span the ladder: policy ordering (via CandidateQuery)
        // replaces grade ordering; the whole-ladder request keeps serving
        // labels neutral (no "degraded" grade claims on policy choices)
        _ if task_entry.is_some() => reg.ladder.whole_ladder_request(),
        None => match reg.ladder.parse_request(&raw_model) {
            Some(r) => r,
            None => {
                return wire_error(
                    wire,
                    400,
                    "unknown_grade",
                    format!(
                        "model {raw_model:?}: not a routing group ({}) or grade ({})",
                        reg.groups
                            .iter()
                            .map(|g| g.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                        reg.ladder.list()
                    ),
                )
            }
        },
    };
    let is_stream = payload
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // E10b: a token's group scope applies to the CLIENT-FACING surface —
    // the requested id (group or group-grade, task route included). Scoped
    // tokens must address an allowed id; out-of-scope requests never reach
    // candidate selection, so out-of-scope upstreams are never contacted.
    if let Some(groups) = tok_scopes.as_ref().and_then(|s| s.groups.as_ref()) {
        if !groups
            .iter()
            .any(|p| crate::glob::glob_match(p, &raw_model))
        {
            return wire_error(
                wire,
                403,
                "arouter_scope",
                format!(
                    "token {} is not scoped to model {raw_model:?} (allows: {:?})",
                    caller.name, groups
                ),
            );
        }
    }
    // Task routes additionally respect use-case/policy scopes; legacy
    // pools/grades scopes keep intersecting the candidate set below —
    // the alias never broadens restricted access.
    if let Some((route, _)) = &task_entry {
        if let Some(scopes) = tok_scopes.as_ref() {
            if let Err(reason) = scopes.task_route_permitted(route) {
                return wire_error(
                    wire,
                    403,
                    "arouter_scope",
                    format!("token {}: {reason} for {raw_model:?}", caller.name),
                );
            }
        }
    }

    // review F3: ASK for usage on streams — many upstreams omit token
    // counts from SSE unless stream_options.include_usage is set, and
    // missing usage silently became zero spend.
    if is_stream {
        match payload
            .get_mut("stream_options")
            .and_then(|v| v.as_object_mut())
        {
            Some(o) => {
                o.insert("include_usage".into(), serde_json::Value::Bool(true));
            }
            None => {
                payload["stream_options"] = serde_json::json!({ "include_usage": true });
            }
        }
    }

    // Cross-pool fallback: groups carry their own configured fallback
    // list (F13); the legacy grade surface stays explicit opt-in only
    // (docs/routing.md §2) — the guard against surprise charges. Targets
    // still pass their own budget preflight inside try_candidates.
    // (Hoisted above the candidate walk so the T10 exemption decision
    // can see the whole requested route, including fallback targets.)
    let cross: Vec<crate::config::Pool> = match &group_sel {
        Some((g, _)) => g.fallback.clone(),
        None => reg
            .profiles
            .get(profile)
            .map(|p| p.fallback.cross_pool.clone())
            .unwrap_or_else(|| reg.base_fallback.cross_pool.clone())
            .unwrap_or_default()
            .iter()
            .filter_map(|p| crate::config::Pool::parse(p))
            .collect(),
    };
    // T10 stage 1: the deferred exemption decision. `explicitly_local`
    // must describe the WHOLE requested route — every model selectable
    // by it, not just the path pool: local-pool models (grade routes and
    // pool-form groups), member-form group members, the direct model,
    // and every cross-pool fallback target. A model with mixed pools
    // (e.g. ["local","quota"]) makes the detection a hard reject (plan:
    // "reject any request that permits remote routing, including
    // automatic and mixed pools"); the surviving lifetime restriction
    // then re-validates each actual dispatch anyway.
    let restriction = if let Some(forced) = forced_restriction {
        Some(forced)
    } else if detected_pending {
        let local_only =
            |m: &crate::registry::Model| m.pools.iter().all(|p| *p == crate::config::Pool::Local);
        let local_pool_models_all_local = reg
            .models
            .iter()
            .filter(|m| m.pools.contains(&crate::config::Pool::Local))
            .all(local_only);
        let explicitly_local = pool == "local"
            && task_entry.is_none()
            && local_pool_models_all_local
            && direct_model.is_none_or(local_only)
            && group_sel.is_none_or(|(g, _)| match g.pool {
                // pool-form groups select from their pool (local here)
                Some(_) => true,
                None => g
                    .members
                    .iter()
                    .all(|(i, _)| reg.models.get(*i).map(local_only).unwrap_or(false)),
            })
            && cross.iter().all(|t| *t == crate::config::Pool::Local);
        let trusted = rt.cfg.local_engines.engines.iter().any(|e| e.trusted);
        match crate::security::policy::decide(&rt.cfg.security, &verdict, explicitly_local, trusted)
        {
            crate::security::policy::Decision::TrustedLocalOnly => {
                Some(crate::security::Restriction)
            }
            crate::security::policy::Decision::RejectDetected => {
                if let crate::security::scanner::Verdict::Detected {
                    category,
                    location,
                    matched_text,
                } = &verdict
                {
                    st.metrics.record_security_blocked(category.as_str());
                    tracing::warn!(
                        event = "arouter_security_blocked",
                        reason = category.as_str(),
                        location = %location,
                        matched_text = st.debug_secret_logs.then_some(matched_text.as_str()),
                        "request blocked by secret detection"
                    );
                }
                return crate::security::policy::secret_detected_error(wire == Wire::Anthropic);
            }
            // verdict is Detected here, so Allow/RejectIncomplete are
            // unreachable; fail closed regardless.
            _ => {
                st.metrics.record_security_blocked("inspection_incomplete");
                tracing::warn!(
                    event = "arouter_security_blocked",
                    reason = "inspection_incomplete",
                    "request blocked: unexpected verdict at deferred policy stage"
                );
                return crate::security::policy::incomplete_error(wire == Wire::Anthropic);
            }
        }
    } else {
        None
    };

    // E3/E4: quota + context + budget aware candidate set
    // (docs/routing.md §1/§3). `pre` keeps every health-ok candidate (even
    // quota-exhausted) so the 429 can quote a reset-aware Retry-After.
    let est = quota::estimate_request(&payload);
    // Capability-aware routing: an image prompt routes only to multimodal
    // models, a reasoning_effort only to reasoning models (capabilities
    // resolved in the registry from config → table → name heuristic).
    let required = crate::capabilities::required(&payload);
    let qstate = st.quota.current();
    let query = CandidateQuery {
        profile,
        origin_pool: pool,
        group: group_sel,
        req: &req,
        direct_model,
        task_order: task_entry
            .as_ref()
            .map(|(_, entry)| entry.model_ids.as_slice()),
        scopes: tok_scopes.as_ref(),
        required,
        est: &est,
    };
    let CandidateSet {
        ordered: candidates,
        pre,
    } = CandidateSet::build(&st, &rt, &caller, &query, pool, &qstate);
    let mut final_err: Option<AttemptErr> = None;
    if !candidates.is_empty() {
        match try_candidates(
            &st,
            &rt,
            &caller,
            profile,
            pool,
            &raw_model,
            &req,
            is_stream,
            &mut payload,
            &est,
            &candidates,
            None,
            wire,
            t0,
            restriction,
        )
        .await
        {
            Ok(r) => return r,
            Err(e) => final_err = Some(e),
        }
    }

    // T8: a security policy rejection is terminal — never retried,
    // never failed over, never cross-pool. Return the generic sanitized
    // error immediately.
    if final_err.as_ref().is_some_and(|e| e.policy_rejection) {
        st.metrics.record_security_blocked("restricted_destination");
        return wire_error(
            wire,
            403,
            "restricted_destination",
            "request is restricted to trusted local destinations and no \
             further routing is permitted"
                .into(),
        );
    }
    // (cross was hoisted above the candidate walk for the T10 exemption
    // decision; the fallback walk itself is unchanged.)
    let fallback_targets = cross.clone();
    for target in cross {
        if target.as_str() == pool {
            continue;
        }
        let CandidateSet {
            ordered: tcands,
            pre: tpre,
        } = CandidateSet::build(&st, &rt, &caller, &query, target.as_str(), &qstate);
        if tcands.is_empty() {
            tracing::info!(
                from = pool,
                to = %target,
                profile,
                caller = %caller.name,
                requested = %raw_model,
                considered = tpre.len(),
                "cross-pool fallback has no eligible candidates"
            );
            continue;
        }
        tracing::info!(
            from = pool,
            to = %target,
            profile,
            caller = %caller.name,
            requested = %raw_model,
            candidates = ?tcands.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            "cross-pool fallback"
        );
        match try_candidates(
            &st,
            &rt,
            &caller,
            profile,
            target.as_str(),
            &raw_model,
            &req,
            is_stream,
            &mut payload,
            &est,
            &tcands,
            Some(pool),
            wire,
            t0,
            restriction,
        )
        .await
        {
            Ok(r) => return r,
            Err(e) => {
                // T8: terminal inside the fallback loop too — a policy
                // rejection during fallback stops all further targets.
                if e.policy_rejection {
                    st.metrics.record_security_blocked("restricted_destination");
                    return wire_error(
                        wire,
                        403,
                        "restricted_destination",
                        "request is restricted to trusted local destinations and no \
                         further routing is permitted"
                            .into(),
                    );
                }
                final_err = Some(e)
            }
        }
    }

    // Budget denial outranks generic exhaustion (E4): the caller asked
    // for a chargeable pool and the guard said no.
    if let Some(e) = &final_err {
        if let Some(d) = &e.denial {
            if e.denials == e.attempts {
                st.metrics.record_limit("budget_denied", d.layer, d.window);
                tracing::warn!(
                    event = "arouter_limit",
                    reason = "budget_denied",
                    layer = d.layer,
                    window = d.window,
                    spent_usd = d.spent,
                    estimate_usd = d.est,
                    cap_usd = d.cap,
                    profile,
                    "request exceeds spend cap"
                );
                return budget_error(d, profile, &raw_model, wire);
            }
        }
    }
    st.metrics.record_exhausted(
        pool,
        profile,
        &caller.name,
        caller.project.as_deref(),
        &raw_model,
    );
    let retry = quota::nearest_retry_unix(&qstate, &rt.provider_map, &pre)
        .map(|t| t.saturating_sub(quota::unix_now()).max(1))
        .filter(|s| *s > 0);
    let mut extra: Vec<(header::HeaderName, String)> = vec![];
    if let Some(secs) = retry {
        extra.push((header::RETRY_AFTER, secs.to_string()));
    }
    let detail = final_err.map(|e| e.last_error).unwrap_or_else(|| {
        if required.is_empty() {
            "no candidates".into()
        } else {
            format!(
                "no candidates support required capabilities: {}",
                required.names().join(", ")
            )
        }
    });
    tracing::warn!(
        requested = %raw_model,
        pool,
        profile,
        caller = %caller.name,
        fallback_targets = ?fallback_targets,
        candidates_before_quota = pre.len(),
        required_capabilities = ?required.names(),
        detail = %detail,
        "request exhausted"
    );
    if wire == Wire::Anthropic {
        let mut resp = wire_error(
            wire,
            429,
            "arouter_exhausted",
            format!(
                "{} {raw_model} in pool {pool} (profile {profile}) exhausted: {detail}",
                if group_sel.is_some() {
                    "group"
                } else {
                    "grade"
                }
            ),
        );
        if let Some(secs) = retry {
            if let Ok(hv) = header::HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, hv);
            }
        }
        return resp;
    }
    api_error_with(
        429,
        "arouter_exhausted",
        format!(
            "{} {raw_model} in pool {pool} (profile {profile}) exhausted: {detail}",
            if group_sel.is_some() {
                "group"
            } else {
                "grade"
            }
        ),
        &extra,
    )
}

async fn list_models(st: AppState, profile: &str, pool: &str, headers: &HeaderMap) -> Response {
    if let Some(resp) = obs_auth(&st, headers) {
        return resp;
    }
    let rt = st.runtime();
    let reg = &rt.registry;
    if profile != "default" && !reg.profiles.contains_key(profile) {
        return api_error(404, "unknown_profile", profile.to_string());
    }
    if !crate::config::POOLS.contains(&pool) {
        return api_error(404, "unknown_pool", pool.to_string());
    }
    // F13: `/v1/models` lists one entry per routing group × grade with
    // models visible to the profile (`arouter-subscription-A+`, …). The
    // bare group ids and legacy grade tokens stay accepted on requests
    // but are no longer advertised.
    let mut data: Vec<serde_json::Value> = reg
        .groups
        .iter()
        .flat_map(|g| {
            let gid = g.id.clone();
            reg.group_grades(profile, g)
                .into_iter()
                .map(move |(tok, _)| {
                    serde_json::json!({
                        "id": format!("{gid}-{tok}"),
                        "object": "model",
                        "owned_by": "arouter",
                    })
                })
        })
        .collect();
    // Task routes (plan §Runtime integration): advertise activated routes
    // for their own pool, only when at least one candidate model is visible
    // to the profile. Scope narrowing is not applied here (consistent with
    // group entries); an out-of-scope request still fails closed.
    for ((use_case, policy), entry) in rt.task_routes.routes() {
        if entry.pool.as_str() == pool
            && entry
                .model_ids
                .iter()
                .filter_map(|id| reg.models.iter().find(|m| &m.id == id))
                .any(|m| reg.visible(m, profile))
        {
            let id = crate::ranking::schema::TaskRoute {
                use_case: *use_case,
                policy: *policy,
            }
            .to_string();
            if !data.iter().any(|entry| entry["id"] == id) {
                data.push(serde_json::json!({
                    "id": id,
                    "object": "model",
                    "owned_by": "arouter",
                }));
            }
        }
    }
    for model in &reg.models {
        if model.pools.iter().any(|p| p.as_str() == pool) && reg.visible(model, profile) {
            let id = reg.model_alias(model).unwrap_or_else(|| model.id.clone());
            if !data.iter().any(|entry| entry["id"] == id) {
                data.push(serde_json::json!({
                    "id": id,
                    "object": "model",
                    "owned_by": "arouter",
                }));
            }
        }
    }
    Json(serde_json::json!({ "object": "list", "data": data })).into_response()
}

/// Client-facing wire: openai chat-completions or anthropic messages.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    OpenAi,
    Anthropic,
}

/// api_error that speaks the client's dialect.
pub(crate) fn wire_error(wire: Wire, status: u16, code: &str, message: String) -> Response {
    match wire {
        Wire::OpenAi => api_error(status, code, message),
        Wire::Anthropic => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
            [(header::CONTENT_TYPE, "application/json")],
            crate::translate::anthropic_error(status, code, &message).to_string(),
        )
            .into_response(),
    }
}

fn api_error(status: u16, code: &str, message: String) -> Response {
    api_error_with(status, code, message, &[])
}

pub(crate) fn api_error_with(
    status: u16,
    code: &str,
    message: String,
    extra: &[(header::HeaderName, String)],
) -> Response {
    let body = serde_json::json!({ "error": { "message": message, "type": code } });
    let mut resp = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        Json(body),
    )
        .into_response();
    for (name, value) in extra {
        if let Ok(v) = header::HeaderValue::from_str(value) {
            resp.headers_mut().insert(name, v);
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, LocalEngineConfig, ModelConfig};
    use crate::health::{Health, HealthPolicy};
    use crate::metrics::Metrics;
    use crate::quota::QuotaWatcher;
    use crate::usage::UsageLog;
    use std::sync::{Arc, RwLock};

    async fn restricted_app_state(cfg: Config) -> AppState {
        let keys = crate::config::KeyStore::default();
        let dir = std::env::temp_dir().join(format!(
            "arouter-routes-term-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let rt = Arc::new(Runtime::build(cfg, &keys).unwrap());
        AppState {
            debug_secret_logs: false,
            runtime: Arc::new(RwLock::new(rt)),
            usage: Arc::new(UsageLog::open(dir.to_str().unwrap()).unwrap()),
            metrics: Arc::new(Metrics::new()),
            health: Health::new(HealthPolicy::default()),
            quota: Arc::new(QuotaWatcher::default()),
            local: Arc::new(crate::localeng::LocalEngines::default()),
            sticky: Arc::new(crate::localeng::StickyMap::new(0)),
            http: crate::serve::proxy::client(&crate::config::TimeoutsConfig::default()),
            started: Instant::now(),
            web: Arc::new(crate::web::Web::new(
                &crate::config::WebConfig::default(),
                &dir,
            )),
            tokens: Arc::new(crate::tokens::TokenStore::open(dir.to_str().unwrap()).unwrap()),
            overlay_dir: dir,
            keys: Arc::new(keys),
        }
    }

    #[tokio::test]
    async fn policy_rejection_during_cross_pool_fallback_is_terminal() {
        // Origin pool: a LOCAL model whose upstream fails with an ordinary
        // 500 (so fallback is entered). Fallback target (ondemand): a model
        // whose destination is NOT a trusted endpoint → policy rejection.
        // Expected: sanitized 403 immediately; no remote request; no
        // fallback candidate detail in the response.
        use axum::routing::post;
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/eng/v1/chat/completions",
                post(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        [(header::CONTENT_TYPE, "application/json")],
                        "{\"echo\":\"LEAK-MARKER-ROUTE\"}",
                    )
                }),
            );
            axum::serve(origin, app).await.unwrap();
        });
        let mut cfg = Config::default();
        cfg.local_engines.engines.push(LocalEngineConfig {
            url: format!("http://{origin_addr}/eng"),
            kind: None,
            trusted: true,
        });
        cfg.routing.fallback.cross_pool = Some(vec!["ondemand".into()]);
        cfg.models = vec![
            ModelConfig {
                id: "x/local".into(),
                grade: "B".into(),
                pool: vec!["local".into()],
                base_url: format!("http://{origin_addr}/eng/v1"),
                ..ModelConfig::default()
            },
            ModelConfig {
                id: "x/remote".into(),
                grade: "C".into(),
                pool: vec!["ondemand".into()],
                base_url: "http://127.0.0.1:9/untrusted/v1".into(),
                cost_in: 1.0,
                cost_out: 1.0,
                ..ModelConfig::default()
            },
        ];
        let st = restricted_app_state(cfg).await;
        let body = axum::body::Bytes::from(
            "{\"model\":\"B\",\"messages\":[{\"role\":\"user\",\"content\":\"sync\"}]}".to_string(),
        );
        let resp = handle_chat_restricted(
            st,
            "default",
            "local",
            &HeaderMap::new(),
            body,
            Wire::OpenAi,
            Some(crate::security::Restriction),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let bytes = axum::body::to_bytes(resp.into_body(), 8192).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("restricted_destination"), "{text}");
        assert!(!text.contains("LEAK-MARKER"), "{text}");
        assert!(!text.contains("x/remote"), "{text}");
    }

    #[test]
    fn bearer_extraction() {
        let mut h = HeaderMap::new();
        assert!(bearer_of(&h).is_none());
        h.insert(header::AUTHORIZATION, "Bearer tok-1".parse().unwrap());
        assert_eq!(bearer_of(&h).as_deref(), Some("tok-1"));
        h.insert(header::AUTHORIZATION, "bearer tok-2".parse().unwrap());
        assert_eq!(bearer_of(&h).as_deref(), Some("tok-2"));
        h.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert!(bearer_of(&h).is_none());
        h.insert(req_hdr::API_KEY, "tok-3".parse().unwrap());
        assert_eq!(bearer_of(&h).as_deref(), Some("tok-3"));
    }
}
