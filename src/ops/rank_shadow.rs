//! Shadow comparison (plan §Implementation sequence step 5): what would
//! each proposed task route pick, versus what legacy grade routing picks
//! for the same pool today? Read-only — shadow never publishes, never
//! signals the daemon, and changes no dispatch. The report is the
//! migration gate: enable `ranking.task_routes` only after agreement,
//! coverage, cost deltas, and churn look right.
//!
//! Comparison basis, stated explicitly:
//! - Legacy decision = the first entry of `Registry::attempt_list` for a
//!   whole-ladder request on the route's pool (the legacy analog of "route
//!   me well"). Live quota/health dynamics are not offline-replayable, so
//!   this is the static preference order, not a per-request trace.
//! - Cost delta uses the snapshot's own workload-based `task_usd` and is
//!   only reported when the legacy pick is also a ranked candidate —
//!   otherwise the cost is unknown, never invented.
//! - Churn compares the proposed snapshots against the currently active
//!   `rankings.auto.json` (per-route snapshot diffs, plus routes added or
//!   removed).
use crate::config::Config;
use crate::ops::rank::RankingInput;
use crate::ranking::activation::RouteTable;
use crate::ranking::snapshot::{self, Snapshot};
use crate::registry::Registry;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct ShadowReport {
    pub routes: Vec<RouteShadow>,
    /// Distinct offerings with usable ranking evidence vs all configured
    /// offerings (mapped through `[[ranking.models]]`).
    pub coverage: Coverage,
    /// Per-route churn vs the currently active rankings file.
    pub churn: Vec<ChurnEntry>,
}

#[derive(Debug, Serialize)]
pub struct RouteShadow {
    /// `arouter-<use-case>-<policy>`
    pub route: String,
    pub pool: String,
    /// First policy candidate (what the route WOULD serve).
    pub task_pick: Option<String>,
    /// Candidate order the route would serve, policy order.
    pub task_candidates: Vec<String>,
    /// Excluded candidates with reasons (eligibility, not errors).
    pub task_exclusions: usize,
    /// First legacy attempt for a whole-ladder request on this pool.
    pub legacy_pick: String,
    /// Full legacy attempt order (static: grades, preference, weight).
    pub legacy_candidates: Vec<String>,
    pub agrees: bool,
    /// Position (0-based) of the task pick within the legacy order, when
    /// the pick exists there at all.
    pub task_pick_legacy_position: Option<usize>,
    /// Snapshot workload cost of the task pick, when one is selected.
    pub task_pick_usd: Option<f64>,
    /// `task_pick_usd - legacy_pick_usd`, only when the legacy pick is
    /// also a ranked candidate (same workload basis). Positive = task
    /// route picks the more expensive offering for this workload.
    pub cost_delta_usd: Option<f64>,
    /// Refusal diagnostics for the picked offering when the input carried
    /// them (security use case): fraction of answerable fixtures refused,
    /// with the sample count behind it.
    pub refusal: Option<RefusalStats>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RefusalStats {
    pub rate: f64,
    pub samples: usize,
}

#[derive(Debug, Serialize)]
pub struct Coverage {
    pub offerings_total: usize,
    pub offerings_with_evidence: usize,
}

#[derive(Debug, Serialize)]
pub struct ChurnEntry {
    pub route: String,
    /// `changed`, `added`, or `removed` (vs the active rankings file).
    pub status: String,
}

/// Compare proposed routes (from validated input bundles) against legacy
/// routing for `cfg` and, when `{state_dir}/rankings.auto.json` exists,
/// against the currently active routes. Read-only.
pub fn shadow_report(
    cfg: &Config,
    inputs: &[RankingInput],
    state_dir: &Path,
) -> Result<ShadowReport, String> {
    if inputs.is_empty() {
        return Err("no input bundles to shadow".into());
    }
    let snapshots: Vec<Snapshot> = inputs
        .iter()
        .map(|input| input.build())
        .collect::<Result<_, _>>()?;
    // resolve offerings → model ids exactly as activation would; a
    // snapshot that cannot activate cannot shadow either
    let table = RouteTable::build(cfg, &snapshots)?;
    let registry = Registry::from_config(cfg, &crate::config::KeyStore::default())
        .map_err(|e| format!("registry: {e}"))?;

    // per-model diagnostics resolved the same way activation resolves
    // them: candidate position → entry.model_ids position
    let mut task_usd = BTreeMap::new();
    let mut refusal = BTreeMap::new();
    for (input, snapshot) in inputs.iter().zip(&snapshots) {
        let entry = table
            .routes()
            .find(|((u, p), _)| *u == snapshot.rules.use_case && *p == snapshot.rules.policy)
            .map(|(_, e)| e)
            .expect("table built from these snapshots");
        for candidate in &input.candidates {
            // diagnostics resolve exactly like activation does: candidate
            // position → entry.model_ids position
            let pos = snapshot
                .selection
                .candidates
                .iter()
                .position(|rc| rc.offering_id == candidate.offering.id());
            let model_id = pos.and_then(|pos| entry.model_ids.get(pos));
            if let (Some(pos), Some(model_id)) = (pos, model_id) {
                task_usd.insert(
                    (
                        snapshot.rules.use_case,
                        snapshot.rules.policy,
                        model_id.clone(),
                    ),
                    snapshot.selection.candidates[pos].task_usd,
                );
                if let Some(rate) = candidate.evidence.measurements.unnecessary_refusal_rate {
                    refusal.insert(
                        (
                            snapshot.rules.use_case,
                            snapshot.rules.policy,
                            model_id.clone(),
                        ),
                        RefusalStats {
                            rate,
                            samples: candidate.evidence.measurements.samples,
                        },
                    );
                }
            }
        }
    }

    let offerings = crate::ranking::provider::from_config(cfg)?;
    let offering_ids: BTreeSet<String> = offerings.iter().map(|o| o.id()).collect();
    let seen: BTreeSet<String> = inputs
        .iter()
        .flat_map(|i| i.candidates.iter())
        .map(|c| c.offering.id())
        .collect();

    let mut routes = Vec::new();
    for ((use_case, policy), entry) in table.routes() {
        let route = format!("arouter-{use_case}-{policy}");
        let snapshot = snapshots
            .iter()
            .find(|s| s.rules.use_case == *use_case && s.rules.policy == *policy)
            .expect("table built from these snapshots");
        // legacy: whole-ladder request on the route's pool — the static
        // preference order a legacy client hits today
        let legacy: Vec<String> = registry
            .attempt_list(
                "",
                entry.pool.as_str(),
                &registry.ladder.whole_ladder_request(),
            )
            .iter()
            .map(|m| m.id.clone())
            .collect();
        let legacy_pick = legacy.first().cloned().unwrap_or_default();
        let task_candidates: Vec<String> = entry.model_ids.clone();
        let task_pick = task_candidates.first().cloned();
        let key = |id: &String| (*use_case, *policy, id.clone());
        let task_pick_usd = task_pick
            .as_ref()
            .and_then(|id| task_usd.get(&key(id)).copied());
        let legacy_usd = task_usd.get(&key(&legacy_pick)).copied();
        let cost_delta_usd = match (task_pick_usd, legacy_usd) {
            (Some(t), Some(l)) => Some(t - l),
            _ => None,
        };
        let refusal_stats = task_pick
            .as_ref()
            .and_then(|id| refusal.get(&key(id)).cloned());
        routes.push(RouteShadow {
            route,
            pool: entry.pool.as_str().to_string(),
            agrees: task_pick.as_deref() == Some(legacy_pick.as_str()),
            task_pick_legacy_position: task_pick
                .as_ref()
                .and_then(|pick| legacy.iter().position(|id| id == pick)),
            legacy_candidates: legacy,
            task_exclusions: snapshot.selection.exclusions.len(),
            task_pick,
            task_candidates,
            legacy_pick,
            task_pick_usd,
            cost_delta_usd,
            refusal: refusal_stats,
        });
    }

    // churn vs the currently active rankings file (may not exist yet)
    let mut churn = Vec::new();
    let active_path = state_dir.join("rankings.auto.json");
    if active_path.exists() {
        let active = crate::ranking::activation::load_rankings_file(&active_path)?;
        let active_keys: BTreeSet<(String, String)> = active
            .iter()
            .map(|s| {
                (
                    format!("{}", s.rules.use_case),
                    format!("{}", s.rules.policy),
                )
            })
            .collect();
        for s in &snapshots {
            let key = (
                format!("{}", s.rules.use_case),
                format!("{}", s.rules.policy),
            );
            let route = format!("arouter-{}-{}", s.rules.use_case, s.rules.policy);
            if !active_keys.contains(&key) {
                churn.push(ChurnEntry {
                    route,
                    status: "added".into(),
                });
                continue;
            }
            let old = active
                .iter()
                .find(|o| {
                    format!("{}", o.rules.use_case) == key.0
                        && format!("{}", o.rules.policy) == key.1
                })
                .expect("key present");
            let diff = snapshot::diff(old, s).map_err(|e| format!("diff: {e}"))?;
            let changed = diff.rules_changed
                || diff.evidence_changed
                || diff.inputs_changed
                || diff.exclusions_changed
                || !diff.candidates.is_empty();
            churn.push(ChurnEntry {
                route,
                status: if changed { "changed" } else { "unchanged" }.into(),
            });
        }
        for (use_case, policy) in active_keys {
            if !snapshots.iter().any(|s| {
                format!("{}", s.rules.use_case) == use_case
                    && format!("{}", s.rules.policy) == policy
            }) {
                churn.push(ChurnEntry {
                    route: format!("arouter-{use_case}-{policy}"),
                    status: "removed".into(),
                });
            }
        }
    }

    Ok(ShadowReport {
        routes,
        coverage: Coverage {
            offerings_total: offering_ids.len(),
            offerings_with_evidence: offering_ids.intersection(&seen).count(),
        },
        churn,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_inputs_rejected() {
        let cfg = Config::default();
        assert!(shadow_report(&cfg, &[], Path::new("/nonexistent")).is_err());
    }
}
