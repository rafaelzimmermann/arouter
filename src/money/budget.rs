//! On-demand budget enforcement (docs/routing.md §6): stacked caps
//! (pool / profile / caller, effective = the tightest), preflight cost
//! estimates per candidate, and spend headers.
//!
//! Windows: `daily` = UTC calendar day, `weekly` = rolling 7d,
//! `monthly` = rolling 30d, `pace` = rolling 1h. JSONL keeps the audit
//! trail; the in-memory ring (usage.rs) provides the aggregates.

use crate::config::{BudgetConfig, CallerIdentity, Config};
use crate::usage::{unix_now, UsageLog};

#[derive(Debug, Clone)]
pub struct Denial {
    /// which stacked layer denied: pool | profile | caller | token
    pub layer: &'static str,
    /// daily | weekly | monthly | pace | per_request
    pub window: &'static str,
    pub cap: f64,
    pub spent: f64,
    pub est: f64,
}

impl Denial {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "layer": self.layer,
            "window": self.window,
            "cap_usd": self.cap,
            "spent_usd": (self.spent * 1e6).round() / 1e6,
            "est_usd": (self.est * 1e6).round() / 1e6,
        })
    }
}

fn day_start(now: u64) -> u64 {
    now - (now % 86_400)
}

fn week_start(now: u64) -> u64 {
    now.saturating_sub(7 * 86_400) // rolling 7d
}

fn month_start(now: u64) -> u64 {
    now.saturating_sub(30 * 86_400) // rolling 30d
}

fn hour_start(now: u64) -> u64 {
    now.saturating_sub(3_600)
}

/// Preflight a candidate against every stacked budget layer
/// (docs/routing.md §6). `est_usd` is the request estimate for *this* model;
/// a per-request denial tells the caller to try cheaper candidates,
/// window denials are the pool/profile/caller being out of money.
pub fn preflight(
    usage: &UsageLog,
    cfg: &Config,
    profile: &str,
    caller: &CallerIdentity,
    est_usd: f64,
) -> Result<(), Denial> {
    // read-only path (headers, diagnostics): no reservation placed.
    // Admission is `admit()` — check + hold under one lock (review F2).
    check_all(
        |p, c, since| usage.spend_since("ondemand", p, c, since),
        cfg,
        profile,
        caller,
        est_usd,
    )
}

/// Every stacked layer, evaluated against a `spend(profile, caller,
/// since)` source. Shared by the racy read path (`preflight`) and the
/// atomic admission path (`admit`) so the two can never drift.
fn check_all<S>(
    spend: S,
    cfg: &Config,
    profile: &str,
    caller: &CallerIdentity,
    est_usd: f64,
) -> Result<(), Denial>
where
    S: Fn(Option<&str>, Option<&str>, u64) -> f64,
{
    let pool_b = cfg.pool.get("ondemand").and_then(|p| p.budget.as_ref());
    let prof_b = cfg.profiles.get(profile).and_then(|p| p.budget.as_ref());
    let caller_cfg = cfg.callers.iter().find(|c| c.name == caller.name);
    let caller_day = caller_cfg.and_then(|c| c.budget_usd_day);
    let caller_week = caller_cfg.and_then(|c| c.budget_usd_week);

    let now = unix_now();

    // per-request cap (pool level): skip this candidate, cheaper may pass
    if let Some(b) = pool_b.filter(|b| b.per_request_usd > 0.0) {
        if est_usd > b.per_request_usd {
            return Err(Denial {
                layer: "pool",
                window: "per_request",
                cap: b.per_request_usd,
                spent: 0.0,
                est: est_usd,
            });
        }
    }

    // pool layer
    if let Some(b) = pool_b {
        check_layer(&spend, b, None, None, now, est_usd, "pool")?;
    }
    // F11: per-request cap on the PROFILE layer too — a profile with
    // `per_request_usd = 0.01` must not admit a $1 estimate
    if let Some(b) = prof_b.filter(|b| b.per_request_usd > 0.0) {
        if est_usd > b.per_request_usd {
            return Err(Denial {
                layer: "profile",
                window: "per_request",
                cap: b.per_request_usd,
                spent: 0.0,
                est: est_usd,
            });
        }
    }
    // profile layer (spend within this profile)
    if let Some(b) = prof_b {
        check_layer(&spend, b, Some(profile), None, now, est_usd, "profile")?;
    }
    // caller layer (spend by this caller, any profile)
    if let Some(day) = caller_day.filter(|d| *d > 0.0) {
        let spent = spend(None, Some(&caller.name), day_start(now));
        if spent + est_usd > day {
            return Err(Denial {
                layer: "caller",
                window: "daily",
                cap: day,
                spent,
                est: est_usd,
            });
        }
    }
    if let Some(week) = caller_week.filter(|w| *w > 0.0) {
        let spent = spend(None, Some(&caller.name), week_start(now));
        if spent + est_usd > week {
            return Err(Denial {
                layer: "caller",
                window: "weekly",
                cap: week,
                spent,
                est: est_usd,
            });
        }
    }
    Ok(())
}

/// Atomic admission (review F2): every layer is checked and the est is
/// RESERVED in the same lock, so two concurrent $0.75 requests against
/// a $1 cap cannot both pass. The returned guard releases the hold on
/// drop (failure/cancellation) — call `settle()` when the actual cost
/// lands in the usage log.
pub fn admit(
    usage: &std::sync::Arc<UsageLog>,
    cfg: &Config,
    profile: &str,
    caller: &CallerIdentity,
    est_usd: f64,
) -> Result<ReserveGuard, Denial> {
    let id = usage.admit(
        profile,
        &caller.name,
        crate::usage::RESERVATION_TTL_SECS,
        |scope| {
            check_all(
                |p, c, since| scope.spend_since(p, c, since),
                cfg,
                profile,
                caller,
                est_usd,
            )
            .map(|()| est_usd)
        },
    )?;
    Ok(ReserveGuard {
        usage: usage.clone(),
        id: Some(id),
        token: None,
        settled: std::sync::atomic::AtomicBool::new(false),
    })
}

/// RAII budget hold. Dropping releases it (request failed, was
/// cancelled, or never happened); `settle()` / `settle_ids()` releases it
/// when the actual usage record replaces the estimate.
impl std::fmt::Debug for ReserveGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // id-only: the hold itself has no interesting state
        f.debug_struct("ReserveGuard")
            .field("id", &self.id)
            .finish()
    }
}

pub struct ReserveGuard {
    usage: std::sync::Arc<UsageLog>,
    id: Option<u64>,
    token: Option<crate::tokens::TokenReserveGuard>,
    settled: std::sync::atomic::AtomicBool,
}

impl ReserveGuard {
    pub fn with_token(mut self, token: crate::tokens::TokenReserveGuard) -> Self {
        self.token = Some(token);
        self
    }

    pub fn token_only(
        usage: std::sync::Arc<UsageLog>,
        token: crate::tokens::TokenReserveGuard,
    ) -> Self {
        Self {
            usage,
            id: None,
            token: Some(token),
            settled: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn settle(mut self) {
        self.settled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(id) = self.id {
            self.usage.release_reservation(id);
        }
        // dropping `self.token` releases the token hold
        drop(self.token.take());
    }

    /// Consume this guard without immediately releasing the holds, returning
    /// `(usage_reservation_id, token_hold_id)` so callers can atomically
    /// settle them together with actual recorded spend.
    pub fn settle_ids(mut self) -> (Option<u64>, Option<u64>) {
        self.settled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let usage_id = self.id.take();
        let token_id = self.token.take().map(|t| t.take_id());
        (usage_id, token_id)
    }
}

impl Drop for ReserveGuard {
    fn drop(&mut self) {
        if !self.settled.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(id) = self.id {
                self.usage.release_reservation(id);
            }
        }
    }
}

fn check_layer<S>(
    spend: S,
    b: &BudgetConfig,
    profile: Option<&str>,
    _caller: Option<&str>,
    now: u64,
    est: f64,
    layer: &'static str,
) -> Result<(), Denial>
where
    S: Fn(Option<&str>, Option<&str>, u64) -> f64,
{
    if b.daily_usd > 0.0 {
        let spent = spend(profile, None, day_start(now));
        if spent + est > b.daily_usd {
            return Err(Denial {
                layer,
                window: "daily",
                cap: b.daily_usd,
                spent,
                est,
            });
        }
    }
    if b.weekly_usd > 0.0 {
        let spent = spend(profile, None, week_start(now));
        if spent + est > b.weekly_usd {
            return Err(Denial {
                layer,
                window: "weekly",
                cap: b.weekly_usd,
                spent,
                est,
            });
        }
    }
    if b.monthly_usd > 0.0 {
        let spent = spend(profile, None, month_start(now));
        if spent + est > b.monthly_usd {
            return Err(Denial {
                layer,
                window: "monthly",
                cap: b.monthly_usd,
                spent,
                est,
            });
        }
    }
    if b.pace_hourly_usd > 0.0 {
        let spent = spend(profile, None, hour_start(now));
        if spent + est > b.pace_hourly_usd {
            return Err(Denial {
                layer,
                window: "pace",
                cap: b.pace_hourly_usd,
                spent,
                est,
            });
        }
    }
    Ok(())
}

/// Snapshot of current on-demand spend across all budget windows.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct SpendSummary {
    pub today_usd: f64,
    pub week_usd: f64,
    pub month_usd: f64,
    pub hour_usd: f64,
}

/// Live on-demand spend across the same UTC day / rolling 7d / rolling 30d /
/// rolling 1h windows enforced by `preflight` and `admit`.
pub fn ondemand_spend_summary(usage: &UsageLog) -> SpendSummary {
    let now = unix_now();
    let round6 = |v: f64| (v * 1e6).round() / 1e6;
    SpendSummary {
        today_usd: round6(usage.spend_since("ondemand", None, None, day_start(now))),
        week_usd: round6(usage.spend_since("ondemand", None, None, week_start(now))),
        month_usd: round6(usage.spend_since("ondemand", None, None, month_start(now))),
        hour_usd: round6(usage.spend_since("ondemand", None, None, hour_start(now))),
    }
}

/// `X-Arouter-Budget-Remaining-Today`: tightest remaining across the
/// stacked layers, or None when no daily cap is configured anywhere.
pub fn remaining_today(
    usage: &UsageLog,
    cfg: &Config,
    profile: &str,
    caller: &CallerIdentity,
) -> Option<f64> {
    let now = unix_now();
    let since = day_start(now);
    let mut caps: Vec<f64> = vec![];
    if let Some(b) = cfg.pool.get("ondemand").and_then(|p| p.budget.as_ref()) {
        if b.daily_usd > 0.0 {
            let spent = usage.spend_since("ondemand", None, None, since);
            caps.push(b.daily_usd - spent);
        }
    }
    if let Some(b) = cfg.profiles.get(profile).and_then(|p| p.budget.as_ref()) {
        if b.daily_usd > 0.0 {
            let spent = usage.spend_since("ondemand", Some(profile), None, since);
            caps.push(b.daily_usd - spent);
        }
    }
    if let Some(day) = cfg
        .callers
        .iter()
        .find(|c| c.name == caller.name)
        .and_then(|c| c.budget_usd_day)
        .filter(|d| *d > 0.0)
    {
        let spent = usage.spend_since("ondemand", None, Some(&caller.name), since);
        caps.push(day - spent);
    }
    caps.iter().cloned().fold(None, |acc: Option<f64>, x| {
        Some(match acc {
            Some(a) => a.min(x),
            None => x,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CallerConfig;
    use crate::usage::UsageRecord;

    fn rec(cost: f64, ts: u64, caller: &str, profile: &str) -> UsageRecord {
        UsageRecord {
            ts_unix: ts,
            pool: "ondemand".into(),
            profile: profile.into(),
            caller: caller.into(),
            project: None,
            grade_requested: "A".into(),
            grade_served: "A".into(),
            model: "or/x".into(),
            status: "ok".into(),
            http_status: Some(200),
            tokens_in: None,
            tokens_out: None,
            cost_usd: cost,
            latency_ms: 1,
            ttfb_ms: None,
            degraded: false,
        }
    }

    fn cfg_with(budget: BudgetConfig, caller_day: Option<f64>) -> Config {
        let mut c = Config::default();
        c.pool.insert(
            "ondemand".into(),
            crate::config::PoolConfig {
                preference: "cheapest".into(),
                budget: Some(budget),
            },
        );
        if let Some(d) = caller_day {
            c.callers.push(CallerConfig {
                name: "alice".into(),
                project: None,
                key: None,
                budget_usd_day: Some(d),
                budget_usd_week: None,
            });
        }
        c
    }

    fn alice() -> CallerIdentity {
        CallerIdentity {
            name: "alice".into(),
            project: None,
        }
    }

    #[test]
    fn profile_per_request_cap_denies_big_estimates() {
        // F11: per_request_usd exists on every budget layer — enforce it
        let usage = UsageLog::in_memory();
        let mut cfg = Config::default();
        cfg.pool.insert(
            "ondemand".into(),
            crate::config::PoolConfig {
                preference: "cheapest".into(),
                budget: Some(BudgetConfig::default()),
            },
        );
        cfg.profiles.insert(
            "frugal".into(),
            crate::config::ProfileConfig {
                budget: Some(BudgetConfig {
                    per_request_usd: 0.01,
                    ..BudgetConfig::default()
                }),
                ..Default::default()
            },
        );
        let d = preflight(&usage, &cfg, "frugal", &alice(), 1.0).unwrap_err();
        assert_eq!(d.layer, "profile");
        assert_eq!(d.window, "per_request");
        assert!((d.cap - 0.01).abs() < 1e-9);
        // small estimates still pass
        assert!(preflight(&usage, &cfg, "frugal", &alice(), 0.005).is_ok());
    }

    #[test]
    fn admits_reserve_atomically_against_the_cap() {
        // review F2's reproduced case: two $0.75 estimates against a $1
        // daily cap. check + hold under one lock — the second is denied.
        let usage = std::sync::Arc::new(UsageLog::in_memory());
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 1.0,
                ..BudgetConfig::default()
            },
            None,
        );
        let g1 = admit(&usage, &cfg, "default", &alice(), 0.75).unwrap();
        let e2 = admit(&usage, &cfg, "default", &alice(), 0.75).unwrap_err();
        assert_eq!(e2.layer, "pool");
        assert_eq!(e2.window, "daily");
        // the hold alone (no records yet) is what denied it
        assert!((e2.spent - 0.75).abs() < 1e-9);
        drop(g1);
    }

    #[test]
    fn dropped_guard_releases_the_hold() {
        let usage = std::sync::Arc::new(UsageLog::in_memory());
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 1.0,
                ..BudgetConfig::default()
            },
            None,
        );
        {
            let _g = admit(&usage, &cfg, "default", &alice(), 0.75).unwrap();
            assert!(admit(&usage, &cfg, "default", &alice(), 0.75).is_err());
        } // failed attempt: guard dropped, hold released
        let g2 = admit(&usage, &cfg, "default", &alice(), 0.75).unwrap();
        g2.settle();
    }

    #[test]
    fn settle_then_record_does_not_double_count() {
        let usage = std::sync::Arc::new(UsageLog::in_memory());
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 1.0,
                ..BudgetConfig::default()
            },
            None,
        );
        let g = admit(&usage, &cfg, "default", &alice(), 0.75).unwrap();
        // estimate held
        assert!((usage.spend_since("ondemand", None, None, 0) - 0.75).abs() < 1e-9);
        // request finished: actual cost replaces the hold
        g.settle();
        usage.record(rec(0.60, unix_now(), "alice", "default"));
        assert!((usage.spend_since("ondemand", None, None, 0) - 0.60).abs() < 1e-9);
        assert!(admit(&usage, &cfg, "default", &alice(), 0.30).is_ok());
    }

    #[test]
    fn expired_reservation_stops_counting() {
        let usage = std::sync::Arc::new(UsageLog::in_memory());
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 1.0,
                ..BudgetConfig::default()
            },
            None,
        );
        // ttl 0: expires immediately — a crashed request can't block
        // budgets forever (usage::admit takes the ttl directly)
        let id = usage.admit("default", "alice", 0, |_| Ok(0.75)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(admit(&usage, &cfg, "default", &alice(), 0.75).is_ok());
        usage.release_reservation(id);
    }

    #[test]
    fn no_budget_configured_allows() {
        let usage = UsageLog::in_memory();
        let cfg = Config::default();
        assert!(preflight(&usage, &cfg, "default", &alice(), 5.0).is_ok());
        assert_eq!(remaining_today(&usage, &cfg, "default", &alice()), None);
    }

    #[test]
    fn daily_cap_denies_with_details() {
        let usage = UsageLog::in_memory();
        let now = unix_now();
        usage.record(rec(0.40, now - 60, "bob", "default"));
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 0.50,
                ..Default::default()
            },
            None,
        );
        let d = preflight(&usage, &cfg, "default", &alice(), 0.20).unwrap_err();
        assert_eq!((d.layer, d.window), ("pool", "daily"));
        assert_eq!(d.cap, 0.50);
        assert!((d.spent - 0.40).abs() < 1e-9);
        assert_eq!(d.est, 0.20);
        // old spend outside the day doesn't count
        usage.record(rec(10.0, now - 86_400 * 2, "bob", "default"));
        let d2 = preflight(&usage, &cfg, "default", &alice(), 0.05);
        assert!(d2.is_ok(), "yesterday's spend must not count");
    }

    #[test]
    fn per_request_cap_denies_but_cheaper_passes() {
        let usage = UsageLog::in_memory();
        let cfg = cfg_with(
            BudgetConfig {
                per_request_usd: 0.10,
                ..Default::default()
            },
            None,
        );
        assert!(preflight(&usage, &cfg, "default", &alice(), 0.20).is_err());
        assert!(preflight(&usage, &cfg, "default", &alice(), 0.05).is_ok());
    }

    #[test]
    fn caller_budget_stacks_below_pool() {
        let usage = UsageLog::in_memory();
        let now = unix_now();
        // alice already burned 0.08 of her 0.10 today
        usage.record(rec(0.08, now - 60, "alice", "default"));
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 5.0,
                ..Default::default()
            },
            Some(0.10),
        );
        let d = preflight(&usage, &cfg, "default", &alice(), 0.05).unwrap_err();
        assert_eq!((d.layer, d.window), ("caller", "daily"));
        // remaining = tightest of (5.0 - 0.08 pool, 0.10 - 0.08 caller)
        let rem = remaining_today(&usage, &cfg, "default", &alice()).unwrap();
        assert!((rem - 0.02).abs() < 1e-9, "remaining {rem}");
        // bob isn't caller-budgeted: pool cap applies
        let bob = CallerIdentity {
            name: "bob".into(),
            project: None,
        };
        assert!(preflight(&usage, &cfg, "default", &bob, 0.05).is_ok());
    }

    #[test]
    fn hourly_pace_and_monthly() {
        let usage = UsageLog::in_memory();
        let now = unix_now();
        usage.record(rec(0.90, now - 600, "bob", "default")); // 10min ago
        let cfg = cfg_with(
            BudgetConfig {
                pace_hourly_usd: 1.0,
                ..Default::default()
            },
            None,
        );
        let d = preflight(&usage, &cfg, "default", &alice(), 0.20).unwrap_err();
        assert_eq!(d.window, "pace");

        let usage2 = UsageLog::in_memory();
        usage2.record(rec(4.0, now - 20 * 86_400, "bob", "default")); // 20d ago
        let cfg2 = cfg_with(
            BudgetConfig {
                monthly_usd: 4.0,
                ..Default::default()
            },
            None,
        );
        let d2 = preflight(&usage2, &cfg2, "default", &alice(), 0.10).unwrap_err();
        assert_eq!(d2.window, "monthly");
    }

    #[test]
    fn weekly_budget_pool_profile_caller_and_atomic_holds() {
        let usage = std::sync::Arc::new(UsageLog::in_memory());
        let now = unix_now();
        // 8 days ago: outside rolling 7d window
        usage.record(rec(10.0, now - 8 * 86_400, "bob", "default"));
        // 3 days ago: inside rolling 7d window
        usage.record(rec(1.50, now - 3 * 86_400, "bob", "default"));
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 5.0,
                weekly_usd: 2.0,
                ..Default::default()
            },
            None,
        );
        // 1.50 + 0.40 <= 2.00 passes; atomic hold reserves 0.40 -> 1.90
        let hold = admit(&usage, &cfg, "default", &alice(), 0.40).unwrap();
        // concurrent 0.20 exceeds rolling 7d cap (1.90 + 0.20 > 2.00)
        let denied = admit(&usage, &cfg, "default", &alice(), 0.20).unwrap_err();
        assert_eq!(denied.layer, "pool");
        assert_eq!(denied.window, "weekly");
        assert_eq!(denied.cap, 2.0);
        drop(hold);
        assert!(preflight(&usage, &cfg, "default", &alice(), 0.45).is_ok());

        // caller weekly cap stacks tighter than pool
        let mut cfg_caller = cfg_with(
            BudgetConfig {
                weekly_usd: 10.0,
                ..Default::default()
            },
            None,
        );
        cfg_caller.callers.push(CallerConfig {
            name: "alice".into(),
            budget_usd_week: Some(1.0),
            ..Default::default()
        });
        usage.record(rec(0.80, now - 2 * 86_400, "alice", "default"));
        let d = preflight(&usage, &cfg_caller, "default", &alice(), 0.30).unwrap_err();
        assert_eq!(d.layer, "caller");
        assert_eq!(d.window, "weekly");
        assert_eq!(d.cap, 1.0);
    }

    #[test]
    fn failed_attempts_without_usage_do_not_spend() {
        let usage = UsageLog::in_memory();
        let now = unix_now();
        // an upstream 500 bills nothing: no tokens, no cost — free
        let mut r = rec(0.0, now - 60, "bob", "default");
        r.status = "upstream_error".into();
        r.http_status = Some(500);
        usage.record(r);
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 0.10,
                ..Default::default()
            },
            None,
        );
        assert!(preflight(&usage, &cfg, "default", &alice(), 0.05).is_ok());
    }

    #[test]
    fn billed_usage_spends_even_when_the_stream_died() {
        // review F4: a stream that broke mid-flight AFTER emitting
        // billable tokens still spends — the upstream will bill them
        let usage = UsageLog::in_memory();
        let now = unix_now();
        let mut r = rec(0.09, now - 60, "bob", "default");
        r.status = "aborted".into();
        r.tokens_out = Some(1_000); // scanned before the stream died
        usage.record(r);
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 0.10,
                ..Default::default()
            },
            None,
        );
        let d = preflight(&usage, &cfg, "default", &alice(), 0.05).unwrap_err();
        assert_eq!(d.window, "daily");
    }

    #[test]
    fn daily_and_weekly_spend_persists_across_usage_log_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "arouter-budget-reopen-{}-{}",
            std::process::id(),
            unix_now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let now = unix_now();
        {
            let usage = UsageLog::open(dir.to_str().unwrap()).unwrap();
            usage.record(rec(1.20, now - 2 * 86_400, "alice", "default"));
            usage.record(rec(0.60, now - 60, "alice", "default"));
        }
        // Simulated daemon restart: reopen from disk and verify both daily
        // and rolling 7-day weekly spend are restored from usage.jsonl.
        let reopened = UsageLog::open(dir.to_str().unwrap()).unwrap();
        let cfg = cfg_with(
            BudgetConfig {
                daily_usd: 1.0,
                weekly_usd: 2.0,
                ..Default::default()
            },
            None,
        );
        // Daily: 0.60 spent today + 0.50 > 1.00
        let d_day = preflight(&reopened, &cfg, "default", &alice(), 0.50).unwrap_err();
        assert_eq!(d_day.window, "daily");
        // Weekly: 1.80 spent in last 7d + 0.30 > 2.00 (even though daily allows 0.30)
        let d_week = preflight(&reopened, &cfg, "default", &alice(), 0.30).unwrap_err();
        assert_eq!(d_week.window, "weekly");
        assert!(preflight(&reopened, &cfg, "default", &alice(), 0.15).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
