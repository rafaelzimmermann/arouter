//! E10b — API tokens (`ark_…`).
//!
//! The web admin mints revocable API tokens; callers present them as
//! `Authorization: Bearer ark_…` (or `X-Api-Key`). Scopes only ever
//! NARROW what a token may reach (routing groups, pools, grades, a daily
//! budget): they are intersected with the candidate set BEFORE the grade
//! sort, exactly like the pool boundary — an out-of-scope model is never
//! contacted, not merely deprioritized.
//!
//! Storage: `<state_dir>/tokens.toml`, sha-256 hashes only (the plaintext
//! is shown exactly once at creation), written atomically (tmp + fsync +
//! rename, mode 0600). `auth.require = true` rejects requests with a
//! missing/unknown/revoked token with 401 (review F12 semantics).

use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, RwLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const PREFIX: &str = "ark_";
/// Caller-name prefix in usage records: `token:<name>`. Config callers
/// cannot collide (token names reject `:`).
pub const CALLER_PREFIX: &str = "token:";

/// What a token may reach. Every field is `None` = unrestricted; a set
/// field is an allow-list (globs for groups). Intersection, never union:
/// each set field must pass on its own.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Scopes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grades: Option<Vec<String>>,
    /// Optional task-route narrowing (plan §Runtime integration): allowed
    /// use-case tokens (canonical names plus the `hard-tasks` alias).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_cases: Option<Vec<String>>,
    /// Allowed selection-policy tokens (cheap | balanced | best | fast).
    /// `fast` is selectable: its candidates require measured latency
    /// evidence, so a `fast` route without telemetry stays exhausted
    /// rather than promising routing that cannot happen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_budget_usd: Option<f64>,
}

impl Scopes {
    pub fn unrestricted(&self) -> bool {
        self.groups.is_none()
            && self.pools.is_none()
            && self.grades.is_none()
            && self.use_cases.is_none()
            && self.policies.is_none()
            && self.daily_budget_usd.is_none()
    }

    /// Validate scope tokens (plan: reject invalid combinations at
    /// validation time). Legacy fields are checked against the live
    /// runtime by the caller; use-case/policy tokens are checked here.
    pub fn validate(&self) -> Result<(), String> {
        use crate::ranking::schema::{SelectionPolicy, UseCase};
        if let Some(use_cases) = &self.use_cases {
            for u in use_cases {
                if UseCase::parse(u).is_none() {
                    return Err(format!(
                        "unknown use case {u:?} (valid: {:?})",
                        UseCase::ALL.map(|x| x.as_str())
                    ));
                }
            }
        }
        if let Some(policies) = &self.policies {
            for p in policies {
                if SelectionPolicy::parse(p).is_none() {
                    return Err(format!(
                        "unknown policy {p:?} (valid: cheap | balanced | best | fast)"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Whether a parsed task route may be selected by this token. These
    /// allow-lists narrow exactly like the legacy fields; absent = not
    /// restricted on that dimension. Legacy pools/grades scopes keep
    /// applying to the candidate set itself — they intersect whatever
    /// models the route's policy would pick, so a task alias can never
    /// broaden grade- or pool-restricted access (plan §Runtime
    /// integration: intersect, never union).
    pub fn task_route_permitted(
        &self,
        route: &crate::ranking::schema::TaskRoute,
    ) -> Result<(), &'static str> {
        use crate::ranking::schema::{SelectionPolicy, UseCase};
        if let Some(use_cases) = &self.use_cases {
            if !use_cases
                .iter()
                .any(|u| UseCase::parse(u) == Some(route.use_case))
            {
                return Err("token is not scoped to this use case");
            }
        }
        if let Some(policies) = &self.policies {
            if !policies
                .iter()
                .any(|p| SelectionPolicy::parse(p) == Some(route.policy))
            {
                return Err("token is not scoped to this policy");
            }
        }
        Ok(())
    }
}

/// One stored token. Keyed by `hash` (sha-256 of the full plaintext,
/// including the `ark_` prefix) so lookups never touch plaintext.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    pub id: String,
    pub name: String,
    pub hash: String,
    pub scopes: Scopes,
    pub created_at: u64,
    pub created_by: String,
    pub revoked: bool,
    #[serde(default)]
    pub spent_today_usd: f64,
    /// UTC `YYYY-MM-DD` the spend belongs to; a stale day zeroes the
    /// spend lazily on the next touch (authenticate or charge).
    #[serde(default)]
    pub spend_day: String,
}

/// Token metadata for the admin list — never the hash.
#[derive(Debug, Clone, Serialize)]
pub struct Listed {
    pub id: String,
    pub name: String,
    pub scopes: Scopes,
    pub created_at: u64,
    pub created_by: String,
    pub revoked: bool,
    pub spent_today_usd: f64,
    pub spend_day: String,
}

/// Result of a successful `authenticate`.
pub struct Auth {
    pub name: String,
    pub scopes: Scopes,
}

#[derive(Debug)]
pub struct NameError(pub String);

impl std::fmt::Display for NameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for NameError {}

#[derive(Debug, PartialEq, Eq)]
pub enum AuthError {
    Unknown,
    BudgetExhausted,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Unknown => write!(f, "unknown or revoked api token"),
            AuthError::BudgetExhausted => write!(f, "token daily budget exhausted"),
        }
    }
}
impl std::error::Error for AuthError {}

#[derive(Serialize, Deserialize, Default)]
struct File {
    #[serde(default)]
    token: Vec<TokenRecord>,
}

struct TokenHold {
    id: u64,
    name: String,
    usd: f64,
    day: String,
    expires_unix: u64,
}

#[derive(Default)]
struct StoreState {
    records: BTreeMap<String, TokenRecord>,
    holds: Vec<TokenHold>,
    next_hold_id: u64,
}

impl StoreState {
    fn held_usd(&self, name: &str, today: &str, now: u64) -> f64 {
        self.holds
            .iter()
            .filter(|h| h.name == name && h.day == today && h.expires_unix > now)
            .map(|h| h.usd)
            .sum()
    }
}

/// RAII hold against a token's daily spend cap. Released on drop (failed
/// attempt or cancelled request) or settled atomically via
/// [`TokenStore::settle_by_caller`].
pub struct TokenReserveGuard {
    store: std::sync::Arc<TokenStore>,
    id: u64,
    settled: AtomicBool,
}

impl TokenReserveGuard {
    /// Mark settled and return the hold id for atomic settlement.
    pub fn take_id(self) -> u64 {
        self.settled.store(true, Ordering::SeqCst);
        self.id
    }
}

impl Drop for TokenReserveGuard {
    fn drop(&mut self) {
        if !self.settled.load(Ordering::SeqCst) {
            self.store.release_hold(self.id);
        }
    }
}

pub struct TokenStore {
    /// hash → record + in-flight daily-budget holds (one lock so
    /// authenticate, admit, and settle are atomic)
    inner: RwLock<StoreState>,
    path: PathBuf,
    /// Spend changed since the last durable save. Charges are frequent
    /// (once per settled stream); serializing + fsyncing the whole file
    /// on each one is a per-request fsync. The daemon flushes this on a
    /// timer, and `Drop` flushes once more on shutdown.
    dirty: AtomicBool,
    /// Serializes atomic publishes so two flushes cannot race their
    /// tmp+rename sequence.
    save_lock: Mutex<()>,
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// UTC `YYYY-MM-DD` of a unix timestamp.
pub fn utc_day(ts: u64) -> String {
    // days since epoch → civil date (Howard Hinnant's algorithm)
    let days = (ts / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Seconds until the next UTC midnight after `ts`.
pub fn secs_to_utc_midnight(ts: u64) -> u64 {
    86_400 - ts % 86_400
}

fn sha_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn random_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    getrandom::getrandom(&mut buf).expect("system rng");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

impl TokenStore {
    /// Ephemeral store for tests — `save` is a no-op.
    pub fn in_memory() -> Self {
        Self {
            inner: RwLock::new(StoreState::default()),
            path: PathBuf::new(),
            dirty: AtomicBool::new(false),
            save_lock: Mutex::new(()),
        }
    }

    /// Open `<dir>/tokens.toml`, creating an empty store if absent.
    /// A corrupt file is moved aside (`.broken`) and surfaced — the
    /// daemon still starts, but treats every stored token as unknown
    /// (fail-closed for the tokens themselves).
    pub fn open(dir: &str) -> anyhow::Result<Self> {
        let path = PathBuf::from(dir).join("tokens.toml");
        let mut map = BTreeMap::new();
        if path.exists() {
            match fs::read_to_string(&path) {
                Ok(text) => match toml::from_str::<File>(&text) {
                    Ok(f) => {
                        for rec in f.token {
                            map.insert(rec.hash.clone(), rec);
                        }
                    }
                    Err(e) => {
                        let aside = path.with_extension("toml.broken");
                        let _ = fs::rename(&path, &aside);
                        tracing::error!(
                            path = %path.display(),
                            aside = %aside.display(),
                            error = %e,
                            "tokens.toml unreadable; moved aside, all api tokens now unknown"
                        );
                    }
                },
                Err(e) => {
                    tracing::error!(path = %path.display(), error = %e, "tokens.toml unreadable");
                }
            }
        }
        Ok(Self {
            inner: RwLock::new(StoreState {
                records: map,
                holds: Vec::new(),
                next_hold_id: 0,
            }),
            path,
            dirty: AtomicBool::new(false),
            save_lock: Mutex::new(()),
        })
    }

    /// Verify a plaintext token. Also the spend-day rollover point.
    pub fn authenticate(&self, plaintext: &str) -> Result<Auth, AuthError> {
        let hash = sha_hex(plaintext);
        let now = unix_now();
        let today = utc_day(now);
        let mut inner = self.inner.write().unwrap();
        inner
            .holds
            .retain(|h| h.expires_unix > now && h.day == today);
        let name_and_limit = {
            let rec = inner.records.get_mut(&hash).ok_or(AuthError::Unknown)?;
            if rec.revoked {
                return Err(AuthError::Unknown);
            }
            if rec.spend_day != today {
                rec.spent_today_usd = 0.0;
                rec.spend_day = today.clone();
            }
            (
                rec.name.clone(),
                rec.scopes.clone(),
                rec.spent_today_usd,
                rec.scopes.daily_budget_usd,
            )
        };
        let (name, scopes, spent, limit) = name_and_limit;
        if let Some(limit) = limit {
            let held = inner.held_usd(&name, &today, now);
            if spent + held >= limit {
                return Err(AuthError::BudgetExhausted);
            }
        }
        Ok(Auth { name, scopes })
    }

    /// Atomically check and reserve `est_usd` against a token's
    /// `daily_budget_usd` cap so concurrent requests cannot oversubscribe it.
    /// Returns `Ok(None)` for non-token callers, tokens without a daily cap,
    /// or zero-cost estimates.
    pub fn admit_by_caller(
        self: &std::sync::Arc<Self>,
        caller: &str,
        est_usd: f64,
    ) -> Result<Option<TokenReserveGuard>, crate::budget::Denial> {
        if est_usd <= 0.0 {
            return Ok(None);
        }
        let Some(name) = caller.strip_prefix(CALLER_PREFIX) else {
            return Ok(None);
        };
        let now = unix_now();
        let today = utc_day(now);
        let mut inner = self.inner.write().unwrap();
        inner
            .holds
            .retain(|h| h.expires_unix > now && h.day == today);
        let (spent, limit) = match inner.records.values_mut().find(|r| r.name == name) {
            Some(rec) => {
                if rec.spend_day != today {
                    rec.spent_today_usd = 0.0;
                    rec.spend_day = today.clone();
                }
                let Some(limit) = rec.scopes.daily_budget_usd else {
                    return Ok(None);
                };
                (rec.spent_today_usd, limit)
            }
            None => return Ok(None),
        };
        let held = inner.held_usd(name, &today, now);
        let total = spent + held;
        if total + est_usd > limit {
            return Err(crate::budget::Denial {
                layer: "token",
                window: "daily",
                cap: limit,
                spent: total,
                est: est_usd,
            });
        }
        inner.next_hold_id += 1;
        let id = inner.next_hold_id;
        inner.holds.push(TokenHold {
            id,
            name: name.to_string(),
            usd: est_usd,
            day: today,
            expires_unix: now + crate::usage::RESERVATION_TTL_SECS,
        });
        Ok(Some(TokenReserveGuard {
            store: self.clone(),
            id,
            settled: AtomicBool::new(false),
        }))
    }

    /// Release an in-flight token hold without charging (failed attempt).
    pub fn release_hold(&self, id: u64) {
        self.inner.write().unwrap().holds.retain(|h| h.id != id);
    }

    /// Mint a token. Returns `(listed, plaintext)` — the plaintext is
    /// shown exactly once, only the hash is stored.
    pub fn create(
        &self,
        name: &str,
        scopes: Scopes,
        created_by: &str,
    ) -> Result<(Listed, String), NameError> {
        validate_name(name)?;
        // defense in depth behind the web admin validation: a scope with
        // unparsable use-case/policy tokens can never mint (it would
        // silently match nothing, or promise unselectable routing)
        scopes.validate().map_err(NameError)?;
        {
            let inner = self.inner.read().unwrap();
            if inner.records.values().any(|r| r.name == name) {
                return Err(NameError(format!("token name {name:?} already exists")));
            }
        }
        let plaintext = format!("{PREFIX}{}", random_hex(32));
        let rec = TokenRecord {
            id: format!("tk_{}", random_hex(4)),
            name: name.to_string(),
            hash: sha_hex(&plaintext),
            scopes,
            created_at: unix_now(),
            created_by: created_by.to_string(),
            revoked: false,
            spent_today_usd: 0.0,
            spend_day: utc_day(unix_now()),
        };
        let listed = listed_of(&rec);
        self.inner
            .write()
            .unwrap()
            .records
            .insert(rec.hash.clone(), rec);
        self.save_now();
        Ok((listed, plaintext))
    }

    /// Revoke by id. Returns false if no such id.
    pub fn revoke(&self, id: &str) -> bool {
        let revoked = {
            let mut inner = self.inner.write().unwrap();
            match inner.records.values_mut().find(|r| r.id == id) {
                Some(rec) => {
                    rec.revoked = true;
                    true
                }
                None => return false,
            }
        };
        if revoked {
            self.save_now(); // guard dropped: save takes a read lock
        }
        true
    }

    /// Add spend for the token behind a caller name (`token:<name>`).
    /// Unknown names (config callers, anonymous) are a no-op.
    pub fn charge_by_caller(&self, caller: &str, usd: f64) {
        self.settle_by_caller(None, caller, usd);
    }

    /// Atomically release a token budget hold (if any) and accrue actual
    /// settled spend under one write lock.
    pub fn settle_by_caller(&self, hold_id: Option<u64>, caller: &str, usd: f64) {
        let name = caller.strip_prefix(CALLER_PREFIX);
        if hold_id.is_none() && (usd <= 0.0 || name.is_none()) {
            return;
        }
        let today = utc_day(unix_now());
        let charged = {
            let mut inner = self.inner.write().unwrap();
            if let Some(id) = hold_id {
                inner.holds.retain(|h| h.id != id);
            }
            if usd > 0.0 {
                match name.and_then(|n| inner.records.values_mut().find(|r| r.name == n)) {
                    Some(rec) => {
                        if rec.spend_day != today {
                            rec.spent_today_usd = 0.0;
                            rec.spend_day = today;
                        }
                        rec.spent_today_usd += usd;
                        true
                    }
                    None => false,
                }
            } else {
                false
            }
        };
        if charged {
            // Debounced: a stream finish must not fsync the whole store.
            // The daemon's timer (or Drop) publishes the new spend.
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Publish pending spend changes if any. Called periodically by the
    /// daemon and once from `Drop`. Cheap when nothing changed.
    pub fn flush(&self) {
        if self.dirty.swap(false, Ordering::AcqRel) && !self.save() {
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Immediate durable publish for structural changes (create/revoke)
    /// where losing the write would lose a credential.
    fn save_now(&self) {
        self.dirty.store(false, Ordering::Release);
        if !self.save() {
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Admin listing (never the hash).
    pub fn list(&self) -> Vec<Listed> {
        self.inner
            .read()
            .unwrap()
            .records
            .values()
            .map(listed_of)
            .collect()
    }

    /// Atomic publish: tmp + fsync + rename (0600). Returns whether the
    /// publish succeeded; a failed write leaves the store dirty so the
    /// next flush retries.
    fn save(&self) -> bool {
        if self.path.as_os_str().is_empty() {
            return true; // in-memory store
        }
        let _publish = self.save_lock.lock().unwrap();
        let file = File {
            token: self
                .inner
                .read()
                .unwrap()
                .records
                .values()
                .cloned()
                .collect(),
        };
        let text = match toml::to_string_pretty(&file) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(error = %e, "tokens.toml serialize failed");
                return false;
            }
        };
        let tmp = self.path.with_extension("toml.tmp");
        let write = || -> std::io::Result<()> {
            #[cfg(unix)]
            let mut f = {
                use std::os::unix::fs::OpenOptionsExt;
                fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)?
            };
            #[cfg(not(unix))]
            let mut f = fs::File::create(&tmp)?;
            use std::io::Write;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &self.path)
        };
        match write() {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(path = %self.path.display(), error = %e, "tokens.toml write failed");
                false
            }
        }
    }
}

impl Drop for TokenStore {
    /// Last-chance publish of debounced spend on graceful shutdown.
    fn drop(&mut self) {
        if self.dirty.load(Ordering::Acquire) {
            let _ = self.save();
        }
    }
}

fn listed_of(r: &TokenRecord) -> Listed {
    Listed {
        id: r.id.clone(),
        name: r.name.clone(),
        scopes: r.scopes.clone(),
        created_at: r.created_at,
        created_by: r.created_by.clone(),
        revoked: r.revoked,
        spent_today_usd: r.spent_today_usd,
        spend_day: r.spend_day.clone(),
    }
}

fn validate_name(name: &str) -> Result<(), NameError> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && !name.contains(':')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(NameError(
            "token name: 1-32 chars, [a-zA-Z0-9-_], no ':'".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ranking::schema::TaskRoute;

    #[test]
    fn task_route_scopes_narrow_without_broadening_legacy_scopes() {
        let scopes = Scopes {
            use_cases: Some(vec!["coding".into(), "hard-tasks".into()]),
            policies: Some(vec!["best".into(), "balanced".into()]),
            ..Scopes::default()
        };
        scopes.validate().unwrap();
        // allowed: coding/best, reasoning (via hard-tasks alias)/best
        assert!(scopes
            .task_route_permitted(&TaskRoute::parse("arouter-coding-best").unwrap())
            .is_ok());
        assert!(scopes
            .task_route_permitted(&TaskRoute::parse("arouter-reasoning-balanced").unwrap())
            .is_ok());
        // wrong use case or wrong policy
        assert!(scopes
            .task_route_permitted(&TaskRoute::parse("arouter-vision-best").unwrap())
            .is_err());
        assert!(scopes
            .task_route_permitted(&TaskRoute::parse("arouter-coding-cheap").unwrap())
            .is_err());
        // unrestricted token: routes not narrowed by these fields
        assert!(Scopes::default()
            .task_route_permitted(&TaskRoute::parse("arouter-vision-cheap").unwrap())
            .is_ok());
    }

    #[test]
    fn scope_validation_rejects_unknown_and_blank_tokens() {
        for bad in [
            Scopes {
                use_cases: Some(vec!["telepathy".into()]),
                ..Scopes::default()
            },
            Scopes {
                use_cases: Some(vec!["".into()]),
                ..Scopes::default()
            },
            Scopes {
                policies: Some(vec!["expensive".into()]),
                ..Scopes::default()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
            let store = TokenStore::open(tmpdir().to_str().unwrap()).unwrap();
            assert!(store.create("nope", bad, "test").is_err());
        }
        // `fast` is a valid scope now that selection exists: the route
        // itself stays exhausted until latency evidence is published
        let fast = Scopes {
            policies: Some(vec!["fast".into()]),
            ..Scopes::default()
        };
        assert!(fast.validate().is_ok());
        assert!(fast
            .task_route_permitted(&TaskRoute::parse("arouter-coding-fast").unwrap())
            .is_ok());
        // legacy scopes (no new fields) stay valid and deserialize from
        // the pre-task-route tokens.toml shape
        let legacy: Scopes = serde_json::from_str(r#"{"pools":["quota"],"grades":["A"]}"#).unwrap();
        assert!(legacy.validate().is_ok());
        assert!(legacy.use_cases.is_none() && legacy.policies.is_none());
        assert!(!legacy.unrestricted());
        assert!(legacy
            .task_route_permitted(&TaskRoute::parse("arouter-coding-best").unwrap())
            .is_ok());
        assert!(Scopes::default().unrestricted());
    }

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("arouter-tokens-{}", random_hex(6)));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn utc_day_math() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(86_399), "1970-01-01");
        assert_eq!(utc_day(86_400), "1970-01-02");
        // 2026-10-11 (from unix 1791724800 = 2026-10-11T00:00:00Z)
        assert_eq!(utc_day(1_791_724_800), "2026-10-11");
        assert_eq!(secs_to_utc_midnight(90), 86_310);
        assert_eq!(secs_to_utc_midnight(86_400), 86_400);
    }

    #[test]
    fn create_authenticate_revoke_roundtrip() {
        let dir = tmpdir();
        let store = TokenStore::open(dir.to_str().unwrap()).unwrap();
        let scopes = Scopes {
            groups: Some(vec!["arouter-subscription*".into()]),
            pools: Some(vec!["quota".into(), "local".into()]),
            grades: None,
            use_cases: None,
            policies: None,
            daily_budget_usd: Some(2.0),
        };
        let (listed, plaintext) = store.create("pi", scopes.clone(), "admin").unwrap();
        assert!(plaintext.starts_with(PREFIX));
        assert_eq!(plaintext.len(), PREFIX.len() + 64);
        assert_eq!(listed.name, "pi");
        // hash-only at rest
        let raw = fs::read_to_string(dir.join("tokens.toml")).unwrap();
        assert!(
            !raw.contains(&plaintext),
            "plaintext must never be persisted"
        );

        let auth = store.authenticate(&plaintext).unwrap();
        assert_eq!(auth.name, "pi");
        assert_eq!(auth.scopes, scopes);

        // unknown token
        assert!(matches!(
            store.authenticate(&format!("{PREFIX}nope")),
            Err(AuthError::Unknown)
        ));
        // revoke → unknown
        assert!(store.revoke(&listed.id));
        assert!(matches!(
            store.authenticate(&plaintext),
            Err(AuthError::Unknown)
        ));
        // revoke is idempotent for a known id; unknown ids return false
        assert!(store.revoke(&listed.id), "second revoke is idempotent");
        assert!(!store.revoke("tk_00000000"), "unknown id: no such record");
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = tmpdir();
        let plaintext = {
            let store = TokenStore::open(dir.to_str().unwrap()).unwrap();
            let (_, p) = store.create("rig", Scopes::default(), "admin").unwrap();
            p
        };
        let reopened = TokenStore::open(dir.to_str().unwrap()).unwrap();
        assert_eq!(reopened.authenticate(&plaintext).unwrap().name, "rig");
        assert_eq!(reopened.list().len(), 1);
    }

    #[test]
    fn budget_exhaustion_and_rollover() {
        let dir = tmpdir();
        let store = TokenStore::open(dir.to_str().unwrap()).unwrap();
        let (_, p) = store
            .create(
                "budgeted",
                Scopes {
                    daily_budget_usd: Some(0.19),
                    ..Default::default()
                },
                "admin",
            )
            .unwrap();
        store.charge_by_caller(&format!("{CALLER_PREFIX}budgeted"), 0.10);
        store.charge_by_caller(&format!("{CALLER_PREFIX}budgeted"), 0.09);
        assert!(matches!(
            store.authenticate(&p),
            Err(AuthError::BudgetExhausted)
        ));
        // non-token callers are a no-op
        store.charge_by_caller("anonymous", 5.0);
        store.charge_by_caller("config-caller", 5.0);
        // forge the day forward: the next touch zeroes the spend
        {
            let mut inner = store.inner.write().unwrap();
            let rec = inner.records.values_mut().next().unwrap();
            rec.spend_day = "2000-01-01".into();
        }
        assert!(store.authenticate(&p).is_ok());
    }

    #[test]
    fn token_budget_holds_prevent_oversubscription_and_release_on_drop() {
        let store = std::sync::Arc::new(TokenStore::in_memory());
        let (_, p) = store
            .create(
                "capped",
                Scopes {
                    daily_budget_usd: Some(1.0),
                    ..Default::default()
                },
                "admin",
            )
            .unwrap();
        let caller = format!("{CALLER_PREFIX}capped");
        let h1 = store.admit_by_caller(&caller, 0.70).unwrap().unwrap();
        // Second concurrent $0.50 request cannot both pass a $1.00 daily cap
        let denied = store.admit_by_caller(&caller, 0.50).err().expect("denied");
        assert_eq!(denied.layer, "token");
        assert_eq!(denied.window, "daily");
        // Dropping the hold (failed candidate) releases the budget
        drop(h1);
        let h2 = store.admit_by_caller(&caller, 0.70).unwrap().unwrap();
        // Settling swaps the $0.70 hold for $0.25 actual spend atomically
        store.settle_by_caller(Some(h2.take_id()), &caller, 0.25);
        assert!(store.authenticate(&p).is_ok());
        // Remaining $0.75 accepts a $0.75 hold, then authenticate sees exhaustion
        let h3 = store.admit_by_caller(&caller, 0.75).unwrap().unwrap();
        assert_eq!(
            store.authenticate(&p).err(),
            Some(AuthError::BudgetExhausted)
        );
        drop(h3);
        assert!(store.authenticate(&p).is_ok());
    }

    #[test]
    fn debounced_spend_is_published_by_flush() {
        let dir = tmpdir();
        let store = TokenStore::open(dir.to_str().unwrap()).unwrap();
        store
            .create(
                "debounced",
                Scopes {
                    daily_budget_usd: Some(1.0),
                    ..Default::default()
                },
                "admin",
            )
            .unwrap();
        store.charge_by_caller(&format!("{CALLER_PREFIX}debounced"), 0.25);
        store.flush();
        let reopened = TokenStore::open(dir.to_str().unwrap()).unwrap();
        let listed = reopened.list();
        assert_eq!(listed.len(), 1);
        assert!((listed[0].spent_today_usd - 0.25).abs() < 1e-9);
    }

    #[test]
    fn name_validation() {
        let dir = tmpdir();
        let store = TokenStore::open(dir.to_str().unwrap()).unwrap();
        for bad in ["", "has:colon", "has space", "x".repeat(33).as_str()] {
            assert!(store.create(bad, Scopes::default(), "admin").is_err());
        }
        store
            .create("ok-name_1", Scopes::default(), "admin")
            .unwrap();
        assert!(store
            .create("ok-name_1", Scopes::default(), "admin")
            .is_err());
    }

    #[test]
    fn corrupt_file_fails_closed() {
        let dir = tmpdir();
        fs::write(dir.join("tokens.toml"), "not [ valid toml").unwrap();
        let store = TokenStore::open(dir.to_str().unwrap()).unwrap();
        assert!(store.list().is_empty());
        assert!(dir.join("tokens.toml.broken").exists());
    }
}
