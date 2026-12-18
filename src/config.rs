//! Configuration: TOML schema, defaults, validation, and the key store
//! (resolves `env:NAME` auth specs against the process env plus
//! `~/.config/arouter/.env` and `~/.config/aitop/.env` — single key source
//! shared with aitop).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const RESERVED_PROFILES: [&str; 3] = ["default", "local", "ondemand"];

/// The three serving pools. One canonical list: [`Pool::ALL`] and
/// [`POOLS`] are derived from this enum, so adding a pool is a
/// compile-time change rather than a string hunt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pool {
    Quota,
    Local,
    Ondemand,
}

impl Pool {
    pub const ALL: [Pool; 3] = [Pool::Quota, Pool::Local, Pool::Ondemand];

    pub const fn as_str(self) -> &'static str {
        match self {
            Pool::Quota => "quota",
            Pool::Local => "local",
            Pool::Ondemand => "ondemand",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Pool::ALL.into_iter().find(|p| p.as_str() == s)
    }
}

impl std::str::FromStr for Pool {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown pool {s:?} (valid: {POOLS:?})"))
    }
}

impl std::fmt::Display for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const POOLS: [&str; 3] = [
    Pool::Quota.as_str(),
    Pool::Local.as_str(),
    Pool::Ondemand.as_str(),
];

/// Upstream protocol spoken by a model entry (`[[models]].wire`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WireKind {
    /// OpenAI chat-completions (the default).
    #[default]
    OpenAi,
    /// ChatGPT Codex Responses backend.
    Codex,
    /// Google `generateContent`.
    Gemini,
}

impl WireKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            WireKind::OpenAi => "openai",
            WireKind::Codex => "codex",
            WireKind::Gemini => "gemini",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "openai" => Some(WireKind::OpenAi),
            "codex" => Some(WireKind::Codex),
            "gemini" => Some(WireKind::Gemini),
            _ => None,
        }
    }
}

impl std::str::FromStr for WireKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown wire {s:?} (openai | codex | gemini)"))
    }
}

impl std::fmt::Display for WireKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Within-grade ordering policy (`pool.<name>.preference` or a profile
/// override).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preference {
    Cheapest,
    Fastest,
    Manual,
}

impl Preference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Preference::Cheapest => "cheapest",
            Preference::Fastest => "fastest",
            Preference::Manual => "manual",
        }
    }
}

impl std::str::FromStr for Preference {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "cheapest" => Ok(Preference::Cheapest),
            "fastest" => Ok(Preference::Fastest),
            "manual" => Ok(Preference::Manual),
            _ => Err(format!(
                "unknown preference {s:?} (cheapest | fastest | manual)"
            )),
        }
    }
}

impl std::fmt::Display for Preference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ────────────────────────── routing groups ──────────────────────────

/// `[[groups]]` — the client-facing model surface: `/v1/models` lists one
/// entry per group×grade (e.g. `arouter-subscription-A+`,
/// `arouter-subscription-A`, …). A client picks `group-grade`; the bare
/// group id also works and delegates to the whole ladder. Membership,
/// per-group ladder, and cross-pool fallback are all config; requests
/// route through the standard strategy (grades → weights → quota/health
/// ordering → failover). See `Config::effective_groups()` for the
/// defaults applied when a config defines none.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct GroupConfig {
    /// Client-facing id — the `{group}-{grade}` prefix clients send.
    /// Must not collide with a grade token.
    pub id: String,
    /// Membership form 1: every model in this pool, at its configured
    /// grade. Mutually independent of `members` — both may be set.
    pub pool: Option<String>,
    /// Membership form 2: explicit member model ids (registry ids).
    #[serde(default)]
    pub members: Vec<String>,
    /// Per-member grade override inside the group (member id → token on
    /// the group ladder). Unlisted members keep their configured grade.
    #[serde(default)]
    pub grades: BTreeMap<String, String>,
    /// Group-local ladder override (default: the global `[grades] ladder`).
    #[serde(default)]
    pub ladder: Vec<String>,
    /// Pools to try, in order, when the group itself can't serve.
    #[serde(default)]
    pub fallback: Vec<String>,
}

/// The default group surface, used only when a config defines no
/// `[[groups]]` at all (once you define one, you own the full list):
/// one group per pool, subscription and on-demand falling back to local.
pub fn default_groups() -> Vec<GroupConfig> {
    vec![
        GroupConfig {
            id: "arouter-subscription".into(),
            pool: Some("quota".into()),
            members: vec![],
            grades: BTreeMap::new(),
            ladder: vec![],
            fallback: vec!["local".into()],
        },
        GroupConfig {
            id: "arouter-local".into(),
            pool: Some("local".into()),
            members: vec![],
            grades: BTreeMap::new(),
            ladder: vec![],
            fallback: vec![],
        },
        GroupConfig {
            id: "arouter-ondemand".into(),
            pool: Some("ondemand".into()),
            members: vec![],
            grades: BTreeMap::new(),
            ladder: vec![],
            fallback: vec!["local".into()],
        },
    ]
}

impl Config {
    /// Effective routing groups: the configured `[[groups]]`, or the
    /// pool defaults when none are defined.
    pub fn effective_groups(&self) -> Vec<GroupConfig> {
        if self.groups.is_empty() {
            default_groups()
        } else {
            self.groups.clone()
        }
    }
}

// ────────────────────────────── schema ──────────────────────────────

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub grades: GradesConfig,
    pub routing: RoutingConfig,
    /// Offline identity mappings only; does not enable task routing.
    pub ranking: RankingConfig,
    /// Upstream deadlines (review F5): a connected but stalled upstream
    /// must never block failover — headers, body reads, and SSE chunk
    /// gaps are all bounded, and the candidate list is capped.
    #[serde(default)]
    pub timeouts: TimeoutsConfig,
    #[serde(default)]
    pub quota_watcher: QuotaWatcherConfig,
    /// E3b native intake: `[quota]` — the router asks its upstreams
    /// directly. `[quota_watcher]` (external command) is still accepted
    /// as a legacy alias; `[quota]` wins where both are set.
    #[serde(default)]
    pub quota: QuotaConfig,
    #[serde(default)]
    pub local_engines: LocalEnginesConfig,
    pub pool: BTreeMap<String, PoolConfig>,
    pub profiles: BTreeMap<String, ProfileConfig>,
    pub models: Vec<ModelConfig>,
    /// Client-facing routing groups (F13) — see `GroupConfig`.
    #[serde(default)]
    pub groups: Vec<GroupConfig>,
    pub auth: AuthConfig,
    pub callers: Vec<CallerConfig>,
    /// E10a web interface: static shell, sessions, first-access admin setup.
    #[serde(default)]
    pub web: WebConfig,
    /// Secret detection for request payloads (docs/secret-detection-plan.md).
    /// Inert until the scanner lands (task T6); parsing and validation are
    /// authoritative from day one.
    #[serde(default)]
    pub security: SecurityConfig,
}

/// Offline ranking metadata, independent of serving route configuration.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct RankingConfig {
    pub models: Vec<RankingModelConfig>,
    /// Opt-in task-route serving (plan §Runtime integration): load
    /// `{state_dir}/rankings.auto.json` at (re)build and resolve
    /// `arouter-<use-case>-<policy>` requests through it. Default off —
    /// absent file or invalid snapshots fail closed to no routes with
    /// diagnostics in `/status.json`; legacy grade/group routing is
    /// unaffected either way.
    pub task_routes: bool,
}

/// Explicit identity mapping for a configured model. Prices are separate
/// from legacy costs because omitted legacy costs deserialize as zero.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankingModelConfig {
    pub model_id: String,
    pub canonical_id: String,
    pub account_ref: String,
    pub revision: Option<String>,
    pub reasoning_effort: Option<String>,
    pub quantization: Option<String>,
    pub evaluation_setup: String,
    pub input_per_mtok: Option<f64>,
    pub output_per_mtok: Option<f64>,
}

impl RankingConfig {
    pub fn validate(&self, models: &[ModelConfig]) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for mapping in &self.models {
            if !seen.insert(&mapping.model_id) {
                return Err("ranking: duplicate model mapping".into());
            }
            if models.iter().filter(|m| m.id == mapping.model_id).count() != 1 {
                return Err("ranking: model_id must identify exactly one configured model".into());
            }
            if mapping.canonical_id.trim().is_empty()
                || mapping.evaluation_setup.trim().is_empty()
                || [
                    &mapping.revision,
                    &mapping.reasoning_effort,
                    &mapping.quantization,
                ]
                .iter()
                .any(|v| v.as_ref().is_some_and(|s| s.trim().is_empty()))
            {
                return Err("ranking: identity fields must not be blank".into());
            }
            if mapping.account_ref.is_empty()
                || !mapping
                    .account_ref
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err("ranking: account_ref must be an opaque alphanumeric identifier (., _, - allowed)".into());
            }
            for value in [mapping.input_per_mtok, mapping.output_per_mtok]
                .into_iter()
                .flatten()
            {
                if !value.is_finite() || value < 0.0 {
                    return Err("ranking: token prices must be finite and nonnegative".into());
                }
            }
        }
        Ok(())
    }
}

/// `[web]` — the web shell and its session policy (review: "sessions
/// first"). Disabling it removes `/`, `/app.js`, `/style.css`, `/api/setup`,
/// `/api/login` and `/api/*`; the proxy surface is unaffected either way.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct WebConfig {
    pub enabled: bool,
    /// Session lifetime for the `HttpOnly` cookie.
    pub session_ttl_hours: u64,
}

impl Default for WebConfig {
    fn default() -> Self {
        WebConfig {
            enabled: true,
            session_ttl_hours: 12,
        }
    }
}

/// Upstream deadline policy (review F5). A connected upstream that
/// stalls — before headers, mid-body, or between SSE chunks — is cut
/// so the next candidate can be tried. Also bounds how many
/// candidates one request may burn through.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct TimeoutsConfig {
    /// TCP/TLS connect budget per attempt.
    pub connect_secs: u64,
    /// Deadline for response HEADERS after the request is written.
    /// A stalled-here upstream fails over to the next candidate.
    pub headers_secs: u64,
    /// Maximum gap between body reads (SSE chunk gaps included). Also
    /// bounds buffered body reads. Matches the documented "idle 120s".
    pub idle_secs: u64,
    /// Candidates tried per request (grade order preserved). 0 is
    /// rejected; 1 disables failover.
    pub max_attempts: usize,
}

impl Default for TimeoutsConfig {
    /// The documented defaults: idle 120s, headers 60s, top-3 attempts.
    fn default() -> Self {
        Self {
            connect_secs: 5,
            headers_secs: 60,
            idle_secs: 120,
            max_attempts: 3,
        }
    }
}

impl TimeoutsConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.connect_secs == 0 {
            return Err("timeouts.connect_secs must be >= 1".into());
        }
        if self.headers_secs == 0 {
            return Err("timeouts.headers_secs must be >= 1".into());
        }
        if self.idle_secs == 0 {
            return Err("timeouts.idle_secs must be >= 1".into());
        }
        if self.max_attempts == 0 || self.max_attempts > 16 {
            return Err("timeouts.max_attempts must be 1..=16".into());
        }
        Ok(())
    }

    /// Sane non-stalling defaults for background JSON polling
    /// (quota engine, discovery): quick connect, short reads.
    pub fn poll() -> Self {
        Self {
            connect_secs: 5,
            headers_secs: 15,
            idle_secs: 15,
            max_attempts: 1,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: String,
    pub state_dir: String,
    /// Extra env file to load keys from (default files are always loaded).
    pub env_file: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:3929".into(),
            state_dir: expand_tilde("~/.local/state/arouter"),
            env_file: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct GradesConfig {
    pub ladder: Vec<String>,
}

impl GradesConfig {
    pub fn ladder(&self) -> crate::grades::Ladder {
        if self.ladder.is_empty() {
            crate::grades::Ladder::default()
        } else {
            crate::grades::Ladder::new(self.ladder.clone())
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    pub fallback: FallbackConfig,
    /// Warm-cache stickiness for the local pool (E8): consecutive requests
    /// from one caller for one grade stick to the model that just served
    /// them so the engine's prompt/KV cache stays hot. 0 disables.
    pub sticky_local_secs: u64,
    /// Seconds between upstream model discovery polls (0 = off; SIGHUP
    /// always triggers an immediate re-discovery + reload).
    pub discovery_interval_secs: u64,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            fallback: FallbackConfig::default(),
            // warm-cache stickiness is local-pool-only and grade-preserving,
            // so it is safe to enable out of the box
            sticky_local_secs: 600,
            discovery_interval_secs: 0,
        }
    }
}

impl RoutingConfig {
    pub fn discovery_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.discovery_interval_secs)
    }
}

/// Local-engine awareness (E8): poll ollama/llama.cpp engines so routing
/// can prefer resident models and avoid busy ones.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct LocalEnginesConfig {
    /// Seconds between engine polls (0 = off; arouter then applies no
    /// residency boost and routing behaves as before).
    pub poll_secs: u64,
    pub engines: Vec<LocalEngineConfig>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct LocalEngineConfig {
    /// Engine root, e.g. `http://127.0.0.1:11434` (no `/v1`).
    pub url: String,
    /// `ollama` | `llamacpp` | `auto` (default: auto — probe `/api/ps`,
    /// fall back to `/slots`).
    pub kind: Option<String>,
    /// T7 trust rule: marks this engine as a trusted destination for
    /// requests that contain detected credentials. Requires a loopback
    /// url (validation rejects non-loopback `trusted = true`), direct
    /// local inference, no remote bridge, and no redirects. The `local`
    /// pool name alone confers no trust; default is false.
    pub trusted: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct QuotaWatcherConfig {
    /// Shell-free command line (whitespace split) to run for a snapshot.
    /// Default: `aitop --json`.
    pub command: Option<String>,
    /// Seconds between snapshots (0 disables the watcher; arouter then
    /// routes on health data only and treats quota as unknown).
    pub interval_secs: u64,
    /// Registry provider prefix → aitop panel name (e.g. `zai = "z.ai"`).
    /// Unmapped providers fall back to exact + fuzzy matching.
    pub provider_map: BTreeMap<String, String>,
}

impl Default for QuotaWatcherConfig {
    fn default() -> Self {
        Self {
            command: None,
            interval_secs: 60,
            provider_map: BTreeMap::new(),
        }
    }
}

impl QuotaWatcherConfig {
    pub fn command_or_default(&self) -> String {
        self.command
            .clone()
            .unwrap_or_else(|| "aitop --json".into())
    }
}

/// `[security]` — local secret detection for request payloads
/// (docs/secret-detection-plan.md §Proposed defaults). Every detection
/// category defaults on except entropy, which stays off to avoid false
/// positives on hashes, UUIDs and encoded data. Unknown keys are
/// rejected so typos fail closed at load, not silently at scan time.
/// `enabled` is the master switch: `false` skips scanning entirely and
/// overrides every other flag (they are kept so operators can disable
/// scanning temporarily without losing policy settings —
/// `block_local = true` with `enabled = false` is therefore legal and
/// inert).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// Master switch. `false` skips scanning entirely (inert, no blocks,
    /// no redaction).
    pub enabled: bool,
    /// What happens to a detected credential. `redact` (default)
    /// replaces the matched secret with a `[REDACTED]` placeholder and
    /// forwards the sanitized request; `block` keeps the original
    /// reject-with-400 behavior (docs/secret-detection-plan.md).
    pub strategy: Strategy,
    /// Reject matches even for trusted local destinations (T7: engines
    /// marked `trusted = true` under `[[local_engines.engines]]`).
    /// Block-strategy only: under `redact` there is nothing left to
    /// restrict, the credential never leaves the process.
    pub block_local: bool,
    /// OpenAI / Anthropic / Gemini key formats.
    pub detect_api_keys: bool,
    /// Populated password fields, environment assignments.
    pub detect_passwords: bool,
    /// PEM and OpenSSH private key markers.
    pub detect_private_keys: bool,
    /// GitHub, GitLab, Slack token formats.
    pub detect_tokens: bool,
    /// Credentials embedded in database URIs.
    pub detect_connection_strings: bool,
    /// Off by default: unlabelled high-entropy strings overmatch hashes,
    /// UUIDs and encoded data.
    pub detect_high_entropy: bool,
    /// Scan budget: total inspected text bytes (default 64 MiB).
    pub max_scan_bytes: usize,
    /// Scan budget: JSON nodes walked (default 1,000,000).
    pub max_scan_nodes: usize,
    /// Scan budget: maximum JSON nesting depth (default 128).
    pub max_scan_depth: usize,
    /// Scan budget: maximum size of a bracket-leading embedded JSON
    /// candidate (e.g. serialized tool arguments) before parsing
    /// (default 1 MiB).
    pub max_embedded_json_bytes: usize,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            strategy: Strategy::Redact,
            block_local: false,
            detect_api_keys: true,
            detect_passwords: true,
            detect_private_keys: true,
            detect_tokens: true,
            detect_connection_strings: true,
            detect_high_entropy: false,
            max_scan_bytes: 64 * 1024 * 1024,
            max_scan_nodes: 1_000_000,
            max_scan_depth: 128,
            max_embedded_json_bytes: 1024 * 1024,
        }
    }
}

impl SecurityConfig {
    /// Fail-closed validation: every scan budget must be nonzero, or an
    /// inspection could never complete.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("max_scan_bytes", self.max_scan_bytes),
            ("max_scan_nodes", self.max_scan_nodes),
            ("max_scan_depth", self.max_scan_depth),
            ("max_embedded_json_bytes", self.max_embedded_json_bytes),
        ] {
            if value == 0 {
                return Err(format!("security.{name} must be > 0"));
            }
        }
        Ok(())
    }
}

/// Action taken on a detected credential.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    /// Replace the matched secret with a `[REDACTED]` placeholder in the
    /// forwarded payload and continue processing normally.
    #[default]
    Redact,
    /// Reject the request with a 400 `secret_detected` error before any
    /// upstream contact (the pre-redaction default).
    Block,
}

impl Strategy {
    pub fn is_redact(self) -> bool {
        matches!(self, Strategy::Redact)
    }
}

/// T7 trust rule, shared with the destination enforcement (task T8):
/// parse the engine url exactly the way the HTTP client will
/// (`reqwest::Url` — same url crate reqwest dispatches with), then
/// require http(s), a loopback host, and no userinfo. Returns the
/// normalized host when the url is a loopback destination; otherwise an
/// `Err(reason)` that never echoes userinfo, path, or query. `localhost`
/// is pinned as the only accepted domain form.
pub(crate) fn loopback_host(raw: &str) -> Result<String, String> {
    let u = reqwest::Url::parse(raw).map_err(|e| format!("not a valid url ({e})"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(format!("scheme {:?} is not http(s)", u.scheme()));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("url must not contain userinfo (user:password@)".into());
    }
    let Some(host) = u.host_str() else {
        return Err("url has no host".into());
    };
    // host_str serializes IPv6 with brackets; strip for IpAddr parsing
    let host = host.trim_matches(|c| c == '[' || c == ']');
    if host.eq_ignore_ascii_case("localhost") {
        return Ok("localhost".into());
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_loopback() => Ok(host.to_string()),
        Ok(_) => Err("host is not a loopback address".into()),
        Err(_) => Err(
            "host is not a loopback address (only localhost or a loopback IP is accepted)".into(),
        ),
    }
}

/// Consistency contract for `[[local_engines.engines]]`: `localhost` is
/// accepted in `loopback_host` as a benign loopback synonym, but
/// restricted-request dispatch (`security::destination`) additionally
/// requires a literal loopback IP and no query/fragment. When
/// `trusted = true`, validation rejects `localhost` upfront so a config
/// that passes never fails silently at request time; untrusted engines
/// may use it freely.
pub(crate) fn is_strict_trusted_url(raw: &str) -> bool {
    reqwest::Url::parse(raw).is_ok_and(|u| {
        u.host_str().is_some_and(|host| {
            let host = host.trim_matches(|c| c == '[' || c == ']');
            host != "localhost"
                && host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }) && u.query().is_none()
            && u.fragment().is_none()
    })
}

/// E3b: per-provider manual quota windows (for providers with no quota
/// API at all — pinned by the owner, edited by the web UI later).
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
pub struct QuotaManualWindow {
    /// Registry provider prefix (e.g. `zai`).
    pub provider: String,
    /// Window label shown in monitor/status (e.g. `weekly`).
    pub label: String,
    /// Percent used.
    pub pct: f64,
    /// Seconds until reset (absent/0 = never resets).
    pub resets_in_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct QuotaConfig {
    /// Seconds between native polls (0 disables the engine; quota then
    /// comes only from harvested headers and manual windows).
    pub poll_secs: u64,
    /// Provider prefix → source spec: `headers` | `off` |
    /// `native:openrouter` | `native:zai` | `manual`.
    /// Unlisted providers: openrouter.ai → native:openrouter (documented),
    /// everything else → headers.
    pub sources: BTreeMap<String, String>,
    /// Legacy escape hatch: run an external command for a whole snapshot
    /// (aitop-shaped JSON). Mutually exclusive with native sources per
    /// provider — explicit sources win.
    pub command: Option<String>,
    /// Registry provider prefix → panel name (as before, now per `[quota]`).
    pub provider_map: BTreeMap<String, String>,
    /// Manually pinned windows.
    pub manual: Vec<QuotaManualWindow>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct FallbackConfig {
    /// Pools this pool may fall back into when fully exhausted (opt-in).
    /// Absent/None = none. A profile overlay setting `Some([])` explicitly
    /// DISABLES an inherited base list (empty ≠ unspecified — review F7).
    pub cross_pool: Option<Vec<String>>,
    /// Which grades may serve each requested grade (missing key = default).
    /// Never upward: entries above the requested grade are rejected in
    /// validation and filtered at selection (review F10).
    pub allow: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct PoolConfig {
    /// `cheapest` | `fastest` | `manual` (docs/routing.md §4)
    pub preference: String,
    pub budget: Option<BudgetConfig>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct BudgetConfig {
    pub daily_usd: f64,
    pub weekly_usd: f64,
    pub monthly_usd: f64,
    pub pace_hourly_usd: f64,
    pub per_request_usd: f64,
}

impl BudgetConfig {
    pub fn validate(&self, scope: &str) -> Result<(), String> {
        for (field, value) in [
            ("daily_usd", self.daily_usd),
            ("weekly_usd", self.weekly_usd),
            ("monthly_usd", self.monthly_usd),
            ("pace_hourly_usd", self.pace_hourly_usd),
            ("per_request_usd", self.per_request_usd),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(format!(
                    "{scope}.budget.{field} must be finite and >= 0 (got {value})"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ProfileConfig {
    pub description: String,
    pub preference: Option<String>,
    pub fallback: Option<FallbackConfig>,
    pub budget: Option<BudgetConfig>,
    pub models: Option<VisibilityConfig>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct VisibilityConfig {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    /// Registry id: `provider/model` (the model part defaults the upstream name).
    pub id: String,
    /// Upstream model name sent to the provider; defaults to the part after `/`.
    pub name: Option<String>,
    pub grade: String,
    pub pool: Vec<String>,
    pub context: Option<u64>,
    pub base_url: String,
    /// Auth spec: `env:NAME`, `key:LITERAL`, `none`, or bare env name.
    pub auth: Option<String>,
    pub weight: f64,
    /// $/Mtok input/output (on-demand pool).
    pub cost_in: f64,
    pub cost_out: f64,
    /// Empty = visible in all profiles; otherwise only these profiles.
    pub profiles: Vec<String>,
    /// Set by auto-grading for discovered models (`catalog` /
    /// `heuristic` / `auto`); manual config entries report `manual`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provenance: String,
    /// Upstream wire: `openai` (default, chat-completions), `codex`
    /// (E7 native Codex subscription adapter — the model entry points at
    /// the ChatGPT Codex backend and arouter translates both ways; the
    /// login comes from the Codex CLI, not from an API key), or `gemini`
    /// (Google's `generateContent` JSON API — the entry points at
    /// `generativelanguage.googleapis.com/v1beta` and the key rides
    /// `x-goog-api-key`).
    pub wire: Option<String>,
    /// Rationale string for heuristic/auto grades (auditable).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rationale: String,
    /// Wire-compat role rewrite applied to outgoing `messages` (e.g.
    /// `{ developer = "system" }` for upstreams that predate OpenAI's
    /// `developer` role). Keys/values are chat-completion role names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_map: Option<std::collections::BTreeMap<String, String>>,
    /// Declared capabilities for capability-aware routing: `vision`
    /// (accepts image inputs) and/or `reasoning` (accepts
    /// `reasoning_effort`). A non-empty list is AUTHORITATIVE — it
    /// replaces the curated capability table and name heuristic, so list
    /// the full set; empty/absent auto-derives from table + heuristic.
    /// Requests requiring a capability route only to models that declare it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: None,
            grade: String::new(),
            pool: vec![],
            context: None,
            base_url: String::new(),
            auth: None,
            weight: 1.0,
            cost_in: 0.0,
            cost_out: 0.0,
            profiles: vec![],
            wire: None,
            provenance: String::new(),
            rationale: String::new(),
            role_map: None,
            capabilities: Vec::new(),
        }
    }
}

impl ModelConfig {
    /// Normalized upstream wire (unknown values already rejected by
    /// validation; the default is OpenAI chat-completions).
    pub fn wire_kind(&self) -> WireKind {
        self.wire
            .as_deref()
            .and_then(WireKind::parse)
            .unwrap_or_default()
    }
    pub fn upstream_name(&self) -> &str {
        match &self.name {
            Some(n) => n,
            None => self.id.rsplit('/').next().unwrap_or(&self.id),
        }
    }
}

// ─────────────────────────── callers (multi-user) ───────────────────────────

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct AuthConfig {
    /// true → requests must present a known caller key (401 otherwise) and
    /// `X-Arouter-User`/`-Project` headers are ignored (spoofable without auth).
    pub require: bool,
}

/// A named caller of arouter (developer / bot / pi entry). Distinct API keys
/// let multiple users share one daemon with per-caller metrics; `project`
/// tags usage for per-project tracking.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct CallerConfig {
    pub name: String,
    pub project: Option<String>,
    /// Auth spec like models: `env:NAME` / `key:LITERAL` / `none`.
    pub key: Option<String>,
    /// Per-caller daily cap in USD for the on-demand pool (E4): stacks
    /// below pool/profile caps — the tightest wins.
    pub budget_usd_day: Option<f64>,
    /// Per-caller rolling 7-day cap in USD for the on-demand pool: stacks
    /// below pool/profile caps — the tightest wins.
    pub budget_usd_week: Option<f64>,
}

pub const CALLER_ANONYMOUS: &str = "anonymous";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerIdentity {
    pub name: String,
    pub project: Option<String>,
}

impl CallerIdentity {
    pub fn anonymous() -> Self {
        Self {
            name: CALLER_ANONYMOUS.to_string(),
            project: None,
        }
    }

    pub fn is_anonymous(&self) -> bool {
        self.name == CALLER_ANONYMOUS
    }

    /// `name` or `name/project` — key for stats maps and log labels.
    pub fn stat_key(&self) -> String {
        match &self.project {
            Some(p) => format!("{}/{}", self.name, p),
            None => self.name.clone(),
        }
    }
}

/// Resolved caller table: api key → identity. Built once at startup from
/// config + key store; lookups are lock-free reads of immutable data.
#[derive(Debug, Default)]
pub struct CallerMap {
    by_key: BTreeMap<String, CallerIdentity>,
    require: bool,
}

impl CallerMap {
    pub fn from_config(cfg: &Config, keys: &KeyStore) -> Self {
        let mut by_key = BTreeMap::new();
        for c in &cfg.callers {
            match keys.resolve(&c.key) {
                Some(k) => {
                    by_key.insert(
                        k,
                        CallerIdentity {
                            name: c.name.clone(),
                            project: c.project.clone(),
                        },
                    );
                }
                None => tracing::warn!(
                    caller = c.name,
                    "key spec unresolved; caller not reachable via auth"
                ),
            }
        }
        Self {
            by_key,
            require: cfg.auth.require,
        }
    }

    /// Resolve the caller of a request.
    /// `bearer` = token from `Authorization: Bearer …` or `X-Api-Key`;
    /// `user_hdr`/`project_hdr` = `X-Arouter-User`/`X-Arouter-Project` values
    /// (open mode only). Err(message) → 401.
    pub fn resolve(
        &self,
        bearer: Option<&str>,
        user_hdr: Option<&str>,
        project_hdr: Option<&str>,
    ) -> Result<CallerIdentity, String> {
        let bearer = bearer.map(str::trim).filter(|t| !t.is_empty());
        if let Some(tok) = bearer {
            if let Some(id) = self.by_key.get(tok) {
                return Ok(id.clone());
            }
            if self.require {
                return Err("unknown api key".to_string());
            }
            // open mode: unknown keys degrade to the header/anonymous path
            tracing::warn!(
                "unknown api key presented; continuing as anonymous (set [auth] require to reject)"
            );
        }
        if self.require {
            return Err("missing api key ([auth] require = true)".to_string());
        }
        if let Some(u) = user_hdr.map(str::trim).filter(|t| !t.is_empty()) {
            return Ok(CallerIdentity {
                name: u.to_string(),
                project: project_hdr
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
            });
        }
        Ok(CallerIdentity::anonymous())
    }

    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }
}

// ─────────────────────────── load & validate ───────────────────────────

impl Config {
    /// Load from an explicit path (must exist) or the default location
    /// (`$AROUTER_CONFIG`, else `~/.config/arouter/config.toml`); missing
    /// default config falls back to built-in defaults.
    pub fn load(explicit: Option<&Path>) -> anyhow::Result<Self> {
        let path = match explicit {
            Some(p) => Some(p.to_path_buf()),
            None => default_config_path(),
        };
        match path {
            Some(p) if p.exists() => {
                let raw = std::fs::read_to_string(&p)
                    .map_err(|e| anyhow::anyhow!("read {}: {e}", p.display()))?;
                let cfg: Config = toml::from_str(&raw)
                    .map_err(|e| anyhow::anyhow!("parse {}: {e}", p.display()))?;
                let cfg = cfg.merge_legacy_quota();
                cfg.validate().map_err(anyhow::Error::msg)?;
                Ok(cfg)
            }
            Some(p) if explicit.is_some() => {
                anyhow::bail!("config not found: {}", p.display())
            }
            _ => {
                tracing::warn!(
                    "no config at default path; using built-in defaults (see config.example.toml)"
                );
                let cfg = Config::default();
                cfg.validate().map_err(anyhow::Error::msg)?;
                Ok(cfg)
            }
        }
    }

    /// E3b: `[quota_watcher]` → `[quota]` legacy merge. Fields already
    /// set in `[quota]` win; the alias only fills gaps so existing
    /// configs (and the integration rig) keep working unchanged.
    pub fn merge_legacy_quota(mut self) -> Self {
        let w = self.quota_watcher.clone();
        if self.quota.poll_secs == 0 {
            self.quota.poll_secs = w.interval_secs;
        }
        if self.quota.command.is_none() {
            self.quota.command = w.command.clone();
        }
        for (k, v) in w.provider_map {
            self.quota.provider_map.entry(k).or_insert(v);
        }
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        // E3b: source specs must resolve
        for (prefix, spec) in &self.quota.sources {
            let known = crate::quotaeng::parse_spec(spec).is_some()
                || spec == "command"
                || spec.starts_with("command:");
            if !known {
                return Err(format!(
                    "quota.sources.{prefix}: unknown source {spec:?} \
                     (headers | off | native:openrouter | native:zai | manual | command:<cmd>)"
                ));
            }
        }
        let ladder = self.grades.ladder();
        if ladder.grades.len() < 2 {
            return Err("grades.ladder needs at least two grades".into());
        }
        if ladder.grades.len()
            != ladder
                .grades
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
        {
            return Err("grades.ladder has duplicate grades".into());
        }
        for (name, _p) in &self.profiles {
            if RESERVED_PROFILES.contains(&name.as_str()) {
                return Err(format!("profile name {name:?} is reserved"));
            }
            if let Some(pref) = &_p.preference {
                pref.parse::<Preference>()
                    .map_err(|e| format!("profile {name}: preference: {e}"))?;
            }
            if let Some(v) = &_p.models {
                if !v.include.is_empty() && !v.exclude.is_empty() {
                    return Err(format!(
                        "profile {name}: include and exclude are mutually exclusive"
                    ));
                }
            }
            if let Some(b) = &_p.budget {
                b.validate(&format!("profiles.{name}"))?;
            }
        }
        let mut seen_callers = std::collections::HashSet::new();
        // E10b: `auth.require = true` no longer demands a [[callers]]
        // entry — minted `ark_…` tokens satisfy auth on their own, and
        // the web setup flow creates the admin if none exists.
        for c in &self.callers {
            if c.name.is_empty() {
                return Err("caller name must not be empty".into());
            }
            if c.name == CALLER_ANONYMOUS {
                return Err(format!("caller name {:?} is reserved", c.name));
            }
            if !seen_callers.insert(c.name.clone()) {
                return Err(format!("duplicate caller {:?}", c.name));
            }
            for (field, value) in [
                ("budget_usd_day", c.budget_usd_day),
                ("budget_usd_week", c.budget_usd_week),
            ] {
                if let Some(v) = value {
                    if !v.is_finite() || v < 0.0 {
                        return Err(format!(
                            "caller {}: {field} must be finite and >= 0 (got {v})",
                            c.name
                        ));
                    }
                }
            }
        }
        for (name, allow) in &self.routing.fallback.allow {
            let Some(ceiling) = ladder.rank(name) else {
                return Err(format!("routing.fallback.allow: unknown grade {name:?}"));
            };
            for t in allow {
                let Some(r) = ladder.rank(t) else {
                    return Err(format!(
                        "routing.fallback.allow[{name:?}]: unknown grade {t:?}"
                    ));
                };
                if r < ceiling {
                    return Err(format!(
                        "routing.fallback.allow[{name:?}]: {t:?} is above the requested grade — fallback never routes upward"
                    ));
                }
            }
        }
        for (name, pc) in &self.pool {
            if !POOLS.contains(&name.as_str()) {
                return Err(format!("unknown pool {name:?} (valid: {POOLS:?})"));
            }
            if !pc.preference.is_empty() && pc.preference.parse::<Preference>().is_err() {
                return Err(format!(
                    "pool.{name}.preference: unknown {:?}",
                    pc.preference
                ));
            }
            if let Some(b) = &pc.budget {
                b.validate(&format!("pool.{name}"))?;
            }
        }
        // F13 routing groups — ids, membership, ladders, fallbacks
        let groups = self.effective_groups();
        let mut seen_groups = std::collections::HashSet::new();
        for g in &groups {
            if g.id.is_empty() {
                return Err("group id must not be empty".into());
            }
            if g.id.contains(':') {
                return Err(format!("group id {:?}: ':' is reserved", g.id));
            }
            if !seen_groups.insert(g.id.clone()) {
                return Err(format!("duplicate group id {:?}", g.id));
            }
            if ladder.rank(&g.id).is_some() {
                return Err(format!("group id {:?} collides with a grade token", g.id));
            }
            let gladder = if g.ladder.is_empty() {
                ladder.clone()
            } else {
                let l = crate::grades::Ladder::new(g.ladder.clone());
                if l.grades.len() < 2 {
                    return Err(format!("group {}: ladder needs at least two grades", g.id));
                }
                if l.grades
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    != l.grades.len()
                {
                    return Err(format!("group {}: ladder has duplicate grades", g.id));
                }
                l
            };
            if g.pool.is_none() && g.members.is_empty() {
                return Err(format!("group {}: needs a pool or a members list", g.id));
            }
            if let Some(p) = &g.pool {
                if !POOLS.contains(&p.as_str()) {
                    return Err(format!(
                        "group {}: unknown pool {p:?} (valid: {POOLS:?})",
                        g.id
                    ));
                }
            }
            for t in &g.fallback {
                if !POOLS.contains(&t.as_str()) {
                    return Err(format!(
                        "group {}: unknown fallback pool {t:?} (valid: {POOLS:?})",
                        g.id
                    ));
                }
            }
            for m in &g.members {
                if !self.models.iter().any(|cm| &cm.id == m) {
                    return Err(format!("group {}: unknown member model {m:?}", g.id));
                }
            }
            for (mid, tok) in &g.grades {
                if !self.models.iter().any(|cm| &cm.id == mid) {
                    return Err(format!(
                        "group {}: grades override for unknown model {mid:?}",
                        g.id
                    ));
                }
                if gladder.rank(tok).is_none() {
                    return Err(format!(
                        "group {}: grades[{mid:?}] = {tok:?} is not a token of the group ladder",
                        g.id
                    ));
                }
            }
        }
        for m in &self.models {
            if m.id.is_empty() {
                return Err("model id must not be empty".into());
            }
            if let Some(w) = m.wire.as_deref() {
                if WireKind::parse(w).is_none() {
                    return Err(format!(
                        "model {}: unknown wire {w:?} (openai | codex | gemini)",
                        m.id
                    ));
                }
            }
            // codex models default to the ChatGPT Codex backend and gemini
            // models to Google's JSON API — neither needs an explicit base_url
            if m.base_url.is_empty() && !matches!(m.wire_kind(), WireKind::Codex | WireKind::Gemini)
            {
                return Err(format!("model {}: base_url is required", m.id));
            }
            if ladder.rank(&m.grade).is_none() {
                return Err(format!("model {}: unknown grade {:?}", m.id, m.grade));
            }
            if m.pool.is_empty() {
                return Err(format!("model {}: at least one pool is required", m.id));
            }
            for p in &m.pool {
                if !POOLS.contains(&p.as_str()) {
                    return Err(format!(
                        "model {}: unknown pool {p:?} (valid: {POOLS:?})",
                        m.id
                    ));
                }
            }
            for pr in &m.profiles {
                if RESERVED_PROFILES.contains(&pr.as_str()) {
                    return Err(format!("model {}: {pr:?} is reserved", m.id));
                }
                if !self.profiles.contains_key(pr) {
                    return Err(format!("model {}: unknown profile {pr:?}", m.id));
                }
            }
        }
        self.timeouts.validate()?;
        self.ranking.validate(&self.models)?;
        // T7: trust is explicit and loopback-only — a `trusted` engine on
        // a LAN address or hostname would silently widen the boundary
        // secret-detected requests may be confined to, so fail at load.
        // The error reports the engine index and a reason that never
        // echoes the raw url: engine urls can carry userinfo or query
        // tokens, and those must not end up in load diagnostics.
        for (i, e) in self.local_engines.engines.iter().enumerate() {
            if e.trusted {
                if let Err(reason) = loopback_host(&e.url) {
                    return Err(format!(
                        "local_engines.engines[{i}]: trusted = true requires an http(s) \
                         loopback url without userinfo — {reason}"
                    ));
                }
                if !is_strict_trusted_url(&e.url) {
                    return Err(format!(
                        "local_engines.engines[{i}]: trusted = true requires a literal \
                         loopback IP (not localhost) and no query or fragment, so \
                         trusted dispatch eligibility matches this validation"
                    ));
                }
            }
        }
        self.security.validate()?;
        Ok(())
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("AROUTER_CONFIG") {
        return Some(PathBuf::from(p));
    }
    home_dir().map(|h| h.join(".config/arouter/config.toml"))
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .filter(|h| !h.as_os_str().is_empty())
}

pub fn expand_tilde(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = home_dir() {
            return h.join(rest).to_string_lossy().into_owned();
        }
    }
    p.to_string()
}

// ────────────────────────────── key store ──────────────────────────────

/// Resolves auth specs against the process environment plus env files.
#[derive(Debug, Default, Clone)]
pub struct KeyStore {
    vars: BTreeMap<String, String>,
}

impl KeyStore {
    /// Load `~/.config/arouter/.env` then `~/.config/aitop/.env`
    /// (aitop wins only for keys arouter's file doesn't define), plus an
    /// optional extra path from config.
    pub fn load_default(extra: Option<&str>) -> Self {
        let mut vars = BTreeMap::new();
        let mut paths: Vec<PathBuf> = vec![];
        if let Some(e) = extra {
            paths.push(PathBuf::from(crate::config::expand_tilde(e)));
        }
        if let Some(h) = home_dir() {
            paths.push(h.join(".config/arouter/.env"));
            paths.push(h.join(".config/aitop/.env"));
        }
        for p in paths {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                for (k, v) in parse_env_file(&raw) {
                    vars.entry(k).or_insert(v); // earlier files win
                }
            }
        }
        Self { vars }
    }

    /// Resolve an auth spec: `env:NAME` / `key:LITERAL` / `none` / bare env name.
    pub fn resolve(&self, spec: &Option<String>) -> Option<String> {
        let spec = spec.as_deref()?.trim().to_string();
        if spec.is_empty() || spec == "none" {
            return None;
        }
        if let Some(name) = spec.strip_prefix("key:") {
            return Some(name.to_string());
        }
        let name = spec.strip_prefix("env:").unwrap_or(&spec);
        std::env::var(name)
            .ok()
            .or_else(|| self.vars.get(name).cloned())
    }
}

/// Parse KEY=VALUE lines; ignores blanks, `#` comments; strips quotes.
pub fn parse_env_file(raw: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim().to_string();
        let mut v = v.trim().to_string();
        if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"'))
                || (v.starts_with('\'') && v.ends_with('\'')))
        {
            v = v[1..v.len() - 1].to_string();
        }
        if !k.is_empty() {
            out.push((k, v));
        }
    }
    out
}

// ────────────────────── grades.auto.toml (generated; E2) ──────────────────────

/// Persisted auto-grades written by `arouter models grade --write`
/// (docs/grading.md). Sits between manual config and the built-in
/// catalog in the precedence chain; safe to delete — regenerated.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct AutoGrades {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub generated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<AutoModelEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AutoModelEntry {
    pub id: String,
    pub grade: String,
    #[serde(default)]
    pub pool: Vec<String>,
    #[serde(default)]
    pub provenance: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rationale: String,
}

impl AutoGrades {
    /// Path of `grades.auto.toml` next to the config file.
    pub fn path_for(explicit: Option<&Path>) -> Option<PathBuf> {
        let base = match explicit {
            Some(p) => Some(p.to_path_buf()),
            None => default_config_path(),
        }?;
        base.parent().map(|d| d.join("grades.auto.toml"))
    }

    /// Best-effort load; a missing or malformed file is not an error
    /// (the file is regenerated output, not user input).
    pub fn load(explicit: Option<&Path>) -> Self {
        let Some(p) = Self::path_for(explicit) else {
            return Self::default();
        };
        match std::fs::read_to_string(&p) {
            Ok(raw) => match toml::from_str(&raw) {
                Ok(g) => g,
                Err(e) => {
                    tracing::warn!("ignoring {}: {e}", p.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn write(&self, explicit: Option<&Path>) -> anyhow::Result<PathBuf> {
        let p = Self::path_for(explicit)
            .ok_or_else(|| anyhow::anyhow!("no config directory for grades.auto.toml"))?;
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&p, toml::to_string_pretty(self)?)?;
        Ok(p)
    }

    pub fn grade_for(&self, id: &str) -> Option<&AutoModelEntry> {
        self.models.iter().find(|m| m.id == id)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]

    use super::*;

    #[test]
    fn timeouts_defaults_match_the_docs_and_validate() {
        // review F5: documented defaults idle 120s / top-3, all bounded
        let t = TimeoutsConfig::default();
        assert_eq!(
            (t.connect_secs, t.headers_secs, t.idle_secs, t.max_attempts),
            (5, 60, 120, 3)
        );
        assert!(t.validate().is_ok());
        for bad in [
            TimeoutsConfig {
                connect_secs: 0,
                ..t.clone()
            },
            TimeoutsConfig {
                headers_secs: 0,
                ..t.clone()
            },
            TimeoutsConfig {
                idle_secs: 0,
                ..t.clone()
            },
            TimeoutsConfig {
                max_attempts: 0,
                ..t.clone()
            },
            TimeoutsConfig {
                max_attempts: 17,
                ..t.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        // missing [timeouts] section → defaults, valid
        let mut c = Config::default();
        c.models = vec![model("x/m", "B", &["quota"])];
        assert!(c.validate().is_ok());
    }

    #[test]
    fn upward_fallback_allow_is_rejected() {
        // review F10: fail loud at load, not silently at routing time
        let mut c = Config::default();
        c.models = vec![model("x/m", "B", &["quota"])];
        c.routing
            .fallback
            .allow
            .insert("B".into(), vec!["B".into(), "A+".into()]);
        let err = c.validate().unwrap_err().to_string();
        assert!(err.contains("never routes upward"), "{err}");
        // same-grade and downward stay legal
        c.routing
            .fallback
            .allow
            .insert("B".into(), vec!["B".into(), "C".into()]);
        c.validate().unwrap();
    }

    fn model(id: &str, grade: &str, pool: &[&str]) -> ModelConfig {
        ModelConfig {
            id: id.into(),
            grade: grade.into(),
            pool: pool.iter().map(|s| s.to_string()).collect(),
            base_url: "http://upstream.test/v1".into(),
            ..ModelConfig::default()
        }
    }

    #[test]
    fn defaults_are_valid() {
        let cfg = Config::default();
        cfg.validate().unwrap();
        assert_eq!(cfg.server.bind, "127.0.0.1:3929");
        assert_eq!(cfg.grades.ladder().token(0), "A+");
    }

    #[test]
    fn toml_roundtrip_minimal() {
        let raw = r#"
[[models]]
id = "zai/glm-5.3"
grade = "A+"
pool = ["quota"]
base_url = "https://api.z.ai/api/coding/paas/v4"
auth = "env:ZAI_API_KEY"
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.models.len(), 1);
        assert_eq!(cfg.models[0].upstream_name(), "glm-5.3");
        assert_eq!(cfg.models[0].weight, 1.0); // default
    }

    #[test]
    fn upstream_name_override() {
        let mut m = model("ollama/gemma", "B", &["local"]);
        assert_eq!(m.upstream_name(), "gemma");
        m.name = Some("gemma4:26b".into());
        assert_eq!(m.upstream_name(), "gemma4:26b");
    }

    #[test]
    fn role_map_parses_and_defaults_to_absent() {
        let raw = r#"
[[models]]
id = "deepseek/deepseek-v4-pro"
grade = "A+"
pool = ["ondemand"]
base_url = "https://api.deepseek.com/v1"
role_map = { developer = "system" }
[[models]]
id = "zai/glm-5.3"
grade = "A+"
pool = ["quota"]
base_url = "https://x"
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(
            cfg.models[0].role_map.as_ref().unwrap()["developer"],
            "system"
        );
        assert!(cfg.models[1].role_map.is_none());

        // …and flows into the runtime registry model
        let keys = KeyStore::default();
        let reg = crate::registry::Registry::from_config(&cfg, &keys).unwrap();
        assert_eq!(
            reg.models[0].role_map.get("developer").map(String::as_str),
            Some("system")
        );
        assert!(reg.models[1].role_map.is_empty());
    }

    #[test]
    fn validation_catches_errors() {
        let mut cfg = Config::default();
        cfg.models.push(model("x/bad", "F", &["quota"]));
        assert!(cfg.validate().unwrap_err().contains("unknown grade"));

        let mut cfg = Config::default();
        cfg.models.push(model("x/badpool", "A", &["cloud"]));
        assert!(cfg.validate().unwrap_err().contains("unknown pool"));

        let mut cfg = Config::default();
        cfg.profiles
            .insert("local".into(), ProfileConfig::default());
        assert!(cfg.validate().unwrap_err().contains("reserved"));

        let mut cfg = Config::default();
        cfg.profiles.insert(
            "night".into(),
            ProfileConfig {
                models: Some(VisibilityConfig {
                    include: vec!["*".into()],
                    exclude: vec!["*opus*".into()],
                }),
                ..Default::default()
            },
        );
        assert!(cfg.validate().unwrap_err().contains("mutually exclusive"));
    }

    #[test]
    fn env_file_parsing() {
        let raw = "# comment\n\nZAI_API_KEY=abc\nOPENROUTER_API_KEY=\"sk-or-1\"\nEMPTY=\nBROKEN\nQUOTED='x=y'\n";
        let vars = parse_env_file(raw);
        let m: BTreeMap<_, _> = vars.into_iter().collect();
        assert_eq!(m.get("ZAI_API_KEY").unwrap(), "abc");
        assert_eq!(m.get("OPENROUTER_API_KEY").unwrap(), "sk-or-1");
        assert_eq!(m.get("QUOTED").unwrap(), "x=y");
        assert!(m.contains_key("EMPTY"));
        assert!(!m.contains_key("BROKEN"));
    }

    #[test]
    fn keystore_resolution() {
        let ks = KeyStore::default();
        // key: literal
        assert_eq!(
            ks.resolve(&Some("key:literal-token".into())).as_deref(),
            Some("literal-token")
        );
        // none / empty
        assert_eq!(ks.resolve(&Some("none".into())), None);
        assert_eq!(ks.resolve(&Some("".into())), None);
        assert_eq!(ks.resolve(&None), None);
    }

    #[test]
    fn keystore_env_file_lookup() {
        let mut vars = BTreeMap::new();
        vars.insert("AROUTER_TEST_KEY".to_string(), "from-file".to_string());
        let ks = KeyStore { vars };
        assert_eq!(
            ks.resolve(&Some("env:AROUTER_TEST_KEY".into())).as_deref(),
            Some("from-file")
        );
        // real env wins over file
        std::env::set_var("AROUTER_TEST_KEY", "from-env");
        assert_eq!(
            ks.resolve(&Some("env:AROUTER_TEST_KEY".into())).as_deref(),
            Some("from-env")
        );
        std::env::remove_var("AROUTER_TEST_KEY");
    }

    // ── callers ──

    fn callers_cfg(require: bool) -> Config {
        let mut cfg = Config::default();
        cfg.auth.require = require;
        cfg.callers = vec![
            CallerConfig {
                budget_usd_day: None,
                name: "alice".into(),
                project: Some("arouter".into()),
                key: Some("key:k-alice".into()),
                ..CallerConfig::default()
            },
            CallerConfig {
                budget_usd_day: None,
                name: "ci".into(),
                project: None,
                key: Some("key:k-ci".into()),
                ..CallerConfig::default()
            },
        ];
        cfg
    }

    #[test]
    fn callers_parse_and_validate() {
        let cfg = callers_cfg(false);
        cfg.validate().unwrap();
        let map = CallerMap::from_config(&cfg, &KeyStore::default());
        assert_eq!(map.len(), 2);

        // require with no callers is VALID since E10b — minted `ark_…`
        // tokens satisfy auth on their own and web setup creates the admin
        let mut cfg = Config::default();
        cfg.auth.require = true;
        cfg.validate().unwrap();

        // duplicate / reserved names
        let mut cfg = Config::default();
        cfg.callers = vec![
            CallerConfig {
                budget_usd_day: None,
                name: "a".into(),
                key: None,
                project: None,
                ..CallerConfig::default()
            },
            CallerConfig {
                budget_usd_day: None,
                name: "a".into(),
                key: None,
                project: None,
                ..CallerConfig::default()
            },
        ];
        assert!(cfg.validate().unwrap_err().contains("duplicate"));
        let mut cfg = Config::default();
        cfg.callers = vec![CallerConfig {
            budget_usd_day: None,
            name: "anonymous".into(),
            key: None,
            project: None,
            ..CallerConfig::default()
        }];
        assert!(cfg.validate().unwrap_err().contains("reserved"));
    }

    #[test]
    fn budget_caps_reject_negative_or_non_finite_values() {
        let mut cfg = Config::default();
        cfg.pool.insert(
            "ondemand".into(),
            PoolConfig {
                preference: "cheapest".into(),
                budget: Some(BudgetConfig {
                    daily_usd: 5.0,
                    weekly_usd: 20.0,
                    ..Default::default()
                }),
            },
        );
        cfg.validate().unwrap();

        cfg.pool.get_mut("ondemand").unwrap().budget = Some(BudgetConfig {
            weekly_usd: -1.0,
            ..Default::default()
        });
        assert!(cfg.validate().unwrap_err().contains("weekly_usd"));

        let mut cfg = Config::default();
        cfg.callers = vec![CallerConfig {
            name: "alice".into(),
            budget_usd_week: Some(f64::NAN),
            ..CallerConfig::default()
        }];
        assert!(cfg.validate().unwrap_err().contains("budget_usd_week"));
    }

    #[test]
    fn caller_resolution_bearer() {
        let cfg = callers_cfg(false);
        let map = CallerMap::from_config(&cfg, &KeyStore::default());

        let id = map.resolve(Some("k-alice"), None, None).unwrap();
        assert_eq!(id.name, "alice");
        assert_eq!(id.project.as_deref(), Some("arouter"));
        assert_eq!(id.stat_key(), "alice/arouter");

        // open mode: unknown key falls back to anonymous
        assert_eq!(
            map.resolve(Some("nope"), None, None).unwrap(),
            CallerIdentity::anonymous()
        );
        // no key at all → anonymous
        assert!(map.resolve(None, None, None).unwrap().is_anonymous());
    }

    #[test]
    fn caller_resolution_open_headers() {
        let cfg = callers_cfg(false);
        let map = CallerMap::from_config(&cfg, &KeyStore::default());
        let id = map.resolve(None, Some("alice"), Some("website")).unwrap();
        assert_eq!(id.name, "alice");
        assert_eq!(id.project.as_deref(), Some("website"));
        // user header without project
        let id = map.resolve(None, Some("bob"), Some("")).unwrap();
        assert_eq!(id.stat_key(), "bob");
        // empty headers → anonymous
        assert!(map.resolve(None, Some(""), None).unwrap().is_anonymous());
    }

    #[test]
    fn caller_resolution_required_mode() {
        let cfg = callers_cfg(true);
        let map = CallerMap::from_config(&cfg, &KeyStore::default());
        // missing key → 401
        assert!(map.resolve(None, Some("alice"), None).is_err());
        // unknown key → 401 (even with headers)
        assert!(map.resolve(Some("nope"), Some("alice"), None).is_err());
        // valid key → identity
        assert_eq!(map.resolve(Some("k-ci"), None, None).unwrap().name, "ci");
    }

    #[test]
    fn unresolved_key_specs_are_skipped() {
        let mut cfg = Config::default();
        cfg.callers = vec![CallerConfig {
            budget_usd_day: None,
            name: "ghost".into(),
            project: None,
            key: Some("env:AROUTER_KEY_MISSING_FOR_SURE".into()),
            ..CallerConfig::default()
        }];
        cfg.validate().unwrap();
        let map = CallerMap::from_config(&cfg, &KeyStore::default());
        assert!(map.is_empty());
    }

    // ───────────────────────── routing groups (F13) ─────────────────────────

    #[test]
    fn groups_default_when_absent_and_owned_when_set() {
        let mut cfg = Config::default();
        // no [[groups]] → one per pool, subscription/ondemand → local
        let g = cfg.effective_groups();
        assert_eq!(
            g.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(),
            vec!["arouter-subscription", "arouter-local", "arouter-ondemand"]
        );
        assert_eq!(g[0].fallback, vec!["local".to_string()]);
        cfg.groups = vec![GroupConfig {
            id: "arouter-team".into(),
            pool: Some("quota".into()),
            ..default_groups().pop().unwrap()
        }];
        // one group defined → the user owns the whole list, no merging
        assert_eq!(cfg.effective_groups().len(), 1);
        assert_eq!(cfg.effective_groups()[0].id, "arouter-team");
    }

    #[test]
    fn groups_parse_from_toml() {
        let raw = r#"
            [[models]]
            id = "y/super"
            grade = "A"
            pool = ["quota"]
            base_url = "http://y.test/v1"

            [[groups]]
            id = "arouter-custom2"
            members = ["y/super"]
            grades = { "y/super" = "A+" }
            ladder = ["A+", "A", "B+"]
            fallback = ["local"]

            [[groups]]
            id = "arouter-subscription"
            pool = "quota"
        "#;
        let cfg: Config = toml::from_str(raw).unwrap();
        cfg.validate().unwrap();
        let g = cfg.effective_groups();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].members, vec!["y/super".to_string()]);
        assert_eq!(g[0].grades.get("y/super").map(String::as_str), Some("A+"));
        assert_eq!(g[1].pool.as_deref(), Some("quota"));
    }

    #[test]
    fn group_validation_rejects_bad_config() {
        let base = r#"
            [[models]]
            id = "y/super"
            grade = "A"
            pool = ["quota"]
            base_url = "http://y.test/v1"
        "#;
        let bad = |groups: &str| {
            let cfg: Config = toml::from_str(&format!("{base}\n{groups}")).unwrap();
            cfg.validate().err().unwrap_or_default()
        };
        assert!(bad(r#"[[groups]]
id = "x:y"
pool = "quota""#)
        .contains("reserved"));
        assert!(bad(r#"[[groups]]
id = "A+"
pool = "quota""#)
        .contains("collides with a grade token"));
        assert!(bad(r#"[[groups]]
id = "g"
pool = "nope""#)
        .contains("unknown pool"));
        assert!(bad(r#"[[groups]]
id = "g"
pool = "quota"
fallback = ["nope"]"#)
        .contains("unknown fallback pool"));
        assert!(bad(r#"[[groups]]
id = "g""#)
        .contains("needs a pool or a members list"));
        assert!(bad(r#"[[groups]]
id = "g"
members = ["nope/model"]"#)
        .contains("unknown member model"));
        assert!(bad(r#"[[groups]]
id = "g"
pool = "quota"
grades = { "y/super" = "Z9" }"#)
        .contains("not a token of the group ladder"));
        let cfg: Config = toml::from_str(&format!(
            "{base}\n[[groups]]\nid = \"g\"\npool = \"quota\"\n[[groups]]\nid = \"g\"\npool = \"local\""
        ))
        .unwrap();
        assert!(cfg.validate().unwrap_err().contains("duplicate group id"));
    }

    // ── T1: [security] config plumbing (secret-detection-plan) ──

    #[test]
    fn security_defaults_match_the_plan() {
        let s = SecurityConfig::default();
        assert!(s.enabled);
        assert_eq!(s.strategy, Strategy::Redact);
        assert!(!s.block_local);
        assert!(s.detect_api_keys);
        assert!(s.detect_passwords);
        assert!(s.detect_private_keys);
        assert!(s.detect_tokens);
        assert!(s.detect_connection_strings);
        assert!(!s.detect_high_entropy);
        assert_eq!(s.max_scan_bytes, 64 * 1024 * 1024);
        assert_eq!(s.max_scan_nodes, 1_000_000);
        assert_eq!(s.max_scan_depth, 128);
        assert_eq!(s.max_embedded_json_bytes, 1024 * 1024);
        // missing [security] section in a full config → defaults
        let mut c = Config::default();
        c.models = vec![model("x/m", "B", &["quota"])];
        assert_eq!(c.security, SecurityConfig::default());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn security_rejects_unknown_fields() {
        // typos fail closed at load, not silently at scan time
        let err = toml::from_str::<SecurityConfig>("enabled = true\nentropy = true")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn security_parses_overrides() {
        let s: SecurityConfig =
            toml::from_str("enabled = false\nblock_local = true\ndetect_api_keys = false").unwrap();
        assert!(!s.enabled);
        assert_eq!(s.strategy, Strategy::Redact);
        assert!(s.block_local);
        assert!(!s.detect_api_keys);
        assert!(s.detect_passwords); // untouched fields keep defaults
        let s: SecurityConfig = toml::from_str("strategy = \"block\"").unwrap();
        assert_eq!(s.strategy, Strategy::Block);
        assert!(!s.block_local);
        assert!(toml::from_str::<SecurityConfig>("strategy = \"redact!\"").is_err());
    }

    #[test]
    fn security_scan_budgets_parse_and_zero_fails_closed() {
        let s: SecurityConfig = toml::from_str(
            "max_scan_bytes = 4096\nmax_scan_nodes = 10\nmax_scan_depth = 4\nmax_embedded_json_bytes = 512",
        )
        .unwrap();
        assert_eq!(s.max_scan_bytes, 4096);
        assert_eq!(s.max_scan_nodes, 10);
        assert_eq!(s.max_scan_depth, 4);
        assert_eq!(s.max_embedded_json_bytes, 512);
        assert!(s.validate().is_ok());
        for field in [
            "max_scan_bytes",
            "max_scan_nodes",
            "max_scan_depth",
            "max_embedded_json_bytes",
        ] {
            let bad: SecurityConfig = toml::from_str(&format!("{field} = 0")).unwrap();
            let err = bad.validate().unwrap_err();
            assert!(err.contains(field), "{err}");
        }
    }

    #[test]
    fn trusted_engine_requires_loopback() {
        let mut c = Config::default();
        c.models = vec![model("x/m", "B", &["quota"])];
        // default engine is untrusted — any url is fine
        c.local_engines.engines = vec![LocalEngineConfig {
            url: "http://192.168.1.5:11434".into(),
            kind: None,
            trusted: false,
        }];
        c.validate().unwrap();
        // trusted + non-loopback (or non-url) → rejected by index+reason
        for url in [
            "http://192.168.1.5:11434",
            "http://engines.lan:11434",
            "http://[2001:db8::1]:8080",
            "http://user@10.0.0.9:11434", // userinfo rejected outright
            "127.0.0.1:11434",            // no scheme
            "ftp://127.0.0.1:11434",      // wrong scheme
            "http://127.0.0.1:99999",     // invalid port
            "http://127.0.0.1.evil.com",  // lookalike domain
        ] {
            c.local_engines.engines = vec![LocalEngineConfig {
                url: url.into(),
                kind: None,
                trusted: true,
            }];
            let err = c.validate().unwrap_err().to_string();
            assert!(err.contains("local_engines.engines[0]"), "{url}: {err}");
            assert!(err.contains("loopback"), "{url}: {err}");
        }
        // trusted + loopback → ok (userinfo was the only trusted
        // localhost form now rejected — see the leak test below)
        for url in [
            "http://127.0.0.1:11434",
            "http://[::1]:8080",
            "https://127.0.0.1",
        ] {
            c.local_engines.engines = vec![LocalEngineConfig {
                url: url.into(),
                kind: None,
                trusted: true,
            }];
            c.validate().unwrap_or_else(|e| panic!("{url}: {e}"));
        }
        // strict eligibility: localhost, query and fragment are rejected
        // at load so a passing config never fails dispatch silently
        for url in [
            "http://localhost:11434",
            "http://127.0.0.1:11434?relay=remote",
            "http://127.0.0.1:11434#fragment",
        ] {
            c.local_engines.engines = vec![LocalEngineConfig {
                url: url.into(),
                kind: None,
                trusted: true,
            }];
            assert!(c.validate().is_err(), "{url} must be rejected");
        }
    }

    #[test]
    fn trusted_engine_error_never_echoes_the_url() {
        // engine urls can carry userinfo or query tokens; the load error
        // must report index + reason only, never the raw url
        let mut c = Config::default();
        c.models = vec![model("x/m", "B", &["quota"])];
        c.local_engines.engines = vec![
            LocalEngineConfig {
                url: "http://other:8080".into(),
                kind: None,
                trusted: false,
            },
            LocalEngineConfig {
                url: "http://sk-live-SECRETKEY@evil.example:11434/base?token=abc123".into(),
                kind: None,
                trusted: true,
            },
        ];
        let err = c.validate().unwrap_err().to_string();
        assert!(err.contains("local_engines.engines[1]"), "{err}");
        for leaked in ["SECRETKEY", "token=abc123", "evil.example", "sk-live"] {
            assert!(!err.contains(leaked), "leaked {leaked:?}: {err}");
        }
    }

    #[test]
    fn loopback_host_parsing() {
        for raw in [
            "http://127.0.0.1:11434",
            "http://127.42.0.9:1",
            "http://localhost:11434",
            "http://localhost",
            "http://LOCALHOST:80",
            "http://[::1]:8080",
            "http://[::1]",
            "https://127.0.0.1",
        ] {
            assert!(loopback_host(raw).is_ok(), "{raw}");
        }
        for raw in [
            "http://10.0.0.1:11434",
            "http://192.168.1.5",
            "http://example.com",
            "http://[2001:db8::1]:80",
            "http://127.0.0.1.evil.com",
            "http://1270.0.1:1",
            "http://user:pass@127.0.0.1:11434", // credentials in userinfo
            "http://user@localhost",            // userinfo, loopback host
            "127.0.0.1:11434",                  // no scheme
            "ftp://127.0.0.1:11434",            // unsupported scheme
            "http://127.0.0.1:99999",           // invalid port
            "not a url at all",
            "",
        ] {
            assert!(loopback_host(raw).is_err(), "{raw}");
        }
        // reasons never echo userinfo/query from the raw url
        for raw in [
            "http://sk-live-SECRET@10.0.0.9:11434?token=abc",
            "ftp://127.0.0.1?key=zzz",
        ] {
            let reason = loopback_host(raw).unwrap_err();
            for leaked in ["SECRET", "token=abc", "key=zzz"] {
                assert!(
                    !reason.contains(leaked),
                    "{raw} leaked {leaked:?}: {reason}"
                );
            }
        }
    }
}
