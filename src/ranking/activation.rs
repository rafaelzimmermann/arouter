//! Resolve activated ranking snapshots to registry model ids. Pure lookup:
//! scopes, health, quota, context, capabilities, and budget filtering stay
//! in the request path, exactly like grade routing. A route's candidate
//! order is the snapshot's policy order; the table never widens access —
//! unknown offerings, version mismatches, and duplicate routes fail closed.
use super::schema::{SelectionPolicy, TaskRoute, UseCase};
use super::select::validate_rules;
use super::snapshot::{Snapshot, SCHEMA_VERSION, SCORING_VERSION};
use crate::config::{Config, Pool};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// On-disk activated rankings: `{state_dir}/rankings.auto.json` (plan
/// §Weekly refresh). Snapshots only — no credentials, prompts, or raw
/// artifacts. Hashes detect content changes; they are not signatures.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RankingsFile {
    schema_version: u32,
    routes: Vec<Snapshot>,
}

/// Load and structurally validate the rankings file. Bounded (16 MiB) and
/// sanitized — error messages never echo file contents.
pub fn load_rankings_file(path: &Path) -> Result<Vec<Snapshot>, String> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|_| "rankings file unreadable".to_string())?;
    // Read one byte beyond the limit to detect oversized input without
    // allocating memory proportional to an untrusted file's full size.
    let mut bytes = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "rankings file unreadable".to_string())?;
    if bytes.len() as u64 > LIMIT {
        return Err("rankings file exceeds 16 MiB".into());
    }
    let file: RankingsFile = serde_json::from_slice(&bytes)
        .map_err(|_| "rankings file is invalid JSON/schema".to_string())?;
    if file.schema_version != 1 {
        return Err("rankings file schema version is not 1".into());
    }
    Ok(file.routes)
}

/// One activated route: the pool it selects within plus the ordered
/// model ids (config `[[models]]` ids, in snapshot policy order).
#[derive(Debug, Clone, PartialEq)]
pub struct RouteEntry {
    pub pool: Pool,
    pub model_ids: Vec<String>,
}

/// Activated routes keyed by (use case, policy). Built only from validated
/// snapshots whose offering ids resolve through the config identity
/// mappings (`[[ranking.models]]`) — no name-based matching.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RouteTable {
    routes: BTreeMap<(UseCase, SelectionPolicy), RouteEntry>,
}

impl RouteTable {
    /// Resolve one snapshot to a route entry against the offering→model
    /// map. Shared by the strict and filtering builders.
    fn build_one(
        model_ids: &BTreeMap<String, String>,
        snapshot: &Snapshot,
    ) -> Result<((UseCase, SelectionPolicy), RouteEntry), String> {
        if snapshot.schema_version != SCHEMA_VERSION || snapshot.scoring_version != SCORING_VERSION
        {
            return Err("snapshot schema or scoring version mismatch".into());
        }
        if snapshot.created_at_unix != snapshot.rules.now {
            return Err("snapshot creation time does not match its evaluation time".into());
        }
        let key = (snapshot.rules.use_case, snapshot.rules.policy);
        validate_rules(&snapshot.rules)?;
        let mut resolved = Vec::new();
        for candidate in &snapshot.selection.candidates {
            if !candidate.conservative_quality.is_finite()
                || !(snapshot.rules.quality_floor..=100.0).contains(&candidate.conservative_quality)
            {
                return Err("snapshot candidate quality is invalid or below the floor".into());
            }
            if !candidate.task_usd.is_finite()
                || !(0.0..=snapshot.rules.max_task_usd).contains(&candidate.task_usd)
            {
                return Err("snapshot candidate cost is invalid or exceeds the budget".into());
            }
            if snapshot.rules.policy == SelectionPolicy::Fast
                && !candidate
                    .latency_ms
                    .is_some_and(|ms| ms.is_finite() && ms >= 0.0)
            {
                return Err("fast snapshot candidate requires finite nonnegative latency".into());
            }
            let model_id = model_ids.get(&candidate.offering_id).ok_or_else(|| {
                "snapshot candidate does not resolve to a configured offering".to_string()
            })?;
            resolved.push(model_id.clone());
        }
        if resolved
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != resolved.len()
        {
            return Err("snapshot resolves duplicate model ids".into());
        }
        Ok((
            key,
            RouteEntry {
                pool: snapshot.rules.pool,
                model_ids: resolved,
            },
        ))
    }

    fn offering_map(cfg: &Config) -> Result<BTreeMap<String, String>, String> {
        let mut model_ids = BTreeMap::new();
        for (offering, model_id) in super::provider::from_config_with_refs(cfg)? {
            if model_ids.insert(offering.id(), model_id).is_some() {
                return Err("duplicate offering identity in config mappings".into());
            }
        }
        Ok(model_ids)
    }

    /// `cfg` supplies the offering identity mappings; each snapshot must be
    /// a selection the current scoring versions would still accept, and
    /// every ranked candidate must resolve to exactly one configured model.
    /// Unresolvable or duplicate references reject the whole table: a
    /// partial activation could route on stale or wrong identity data.
    pub fn build(cfg: &Config, snapshots: &[Snapshot]) -> Result<Self, String> {
        let model_ids = Self::offering_map(cfg)?;
        let mut routes = BTreeMap::new();
        for snapshot in snapshots {
            let (key, entry) = Self::build_one(&model_ids, snapshot)?;
            if routes.contains_key(&key) {
                return Err(format!(
                    "duplicate activated route {}-{}",
                    snapshot.rules.use_case, snapshot.rules.policy
                ));
            }
            routes.insert(key, entry);
        }
        Ok(Self { routes })
    }

    /// Runtime activation: per-route fail-closed. A route whose snapshot no
    /// longer validates or whose offerings no longer resolve (e.g. an
    /// overlay-disabled model) is dropped with a reason — hard
    /// ineligibility takes effect immediately — while unaffected routes
    /// stay active. All occurrences of a duplicated route are rejected,
    /// including invalid snapshots, so input order cannot resolve ambiguity.
    pub fn build_filtering(cfg: &Config, snapshots: &[Snapshot]) -> (Self, Vec<String>) {
        let model_ids = match Self::offering_map(cfg) {
            Ok(map) => map,
            Err(e) => {
                return (
                    Self::default(),
                    vec![format!("ranking: activation rejected: {e}")],
                )
            }
        };
        let mut counts = BTreeMap::new();
        for snapshot in snapshots {
            *counts
                .entry((snapshot.rules.use_case, snapshot.rules.policy))
                .or_insert(0) += 1;
        }
        let mut routes = BTreeMap::new();
        let mut dropped = Vec::new();
        for (key, count) in &counts {
            if *count > 1 {
                dropped.push(format!(
                    "ranking: duplicate route {}-{} rejected",
                    key.0, key.1
                ));
            }
        }
        for snapshot in snapshots {
            if counts[&(snapshot.rules.use_case, snapshot.rules.policy)] > 1 {
                continue;
            }
            match Self::build_one(&model_ids, snapshot) {
                Ok((key, entry)) => {
                    routes.insert(key, entry);
                }
                Err(e) => dropped.push(format!(
                    "ranking: route {}-{} dropped: {}",
                    snapshot.rules.use_case, snapshot.rules.policy, e
                )),
            }
        }
        (Self { routes }, dropped)
    }

    /// Ordered model ids for a task route, or `None` when no activated
    /// snapshot covers it (the caller fails closed, like unknown grades).
    /// An empty entry is a valid activated-but-exhausted route.
    pub fn resolve(&self, route: &TaskRoute) -> Option<&RouteEntry> {
        self.routes.get(&(route.use_case, route.policy))
    }

    /// Activated routes (for `/v1/models` listing), deterministic order.
    pub fn routes(&self) -> impl Iterator<Item = (&(UseCase, SelectionPolicy), &RouteEntry)> {
        self.routes.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ranking::compute::TaskUsage;
    use crate::ranking::schema::*;
    use crate::ranking::select::{select, Candidate, SelectionRules};
    use std::collections::BTreeMap;

    #[test]
    fn rankings_loader_bounds_input_and_sanitizes_errors() {
        let dir =
            std::env::temp_dir().join(format!("arouter-ranking-loader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rankings.auto.json");
        // A sparse file exercises the limit without constructing a large
        // test fixture in memory. Size rejection precedes JSON parsing.
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(16 * 1024 * 1024 + 1).unwrap();
        drop(file);
        assert_eq!(
            load_rankings_file(&path).unwrap_err(),
            "rankings file exceeds 16 MiB"
        );
        std::fs::write(&path, b"secret-invalid-input").unwrap();
        assert_eq!(
            load_rankings_file(&path).unwrap_err(),
            "rankings file is invalid JSON/schema"
        );
        std::fs::write(&path, br#"{"schema_version":1,"routes":[]}"#).unwrap();
        assert!(load_rankings_file(&path).unwrap().is_empty());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            load_rankings_file(&path).unwrap_err(),
            "rankings file unreadable"
        );
        std::fs::remove_dir(&dir).unwrap();
    }

    fn config() -> Config {
        toml::from_str(
            r#"
[[models]]
id = "p/alpha"
grade = "A"
pool = ["ondemand"]
base_url = "https://example.test/v1"

[[models]]
id = "p/beta"
grade = "A"
pool = ["ondemand"]
base_url = "https://example.test/v1"

[[ranking.models]]
model_id = "p/alpha"
canonical_id = "canon/alpha"
account_ref = "acct-1"
evaluation_setup = "setup-v1"
input_per_mtok = 2.0
output_per_mtok = 4.0

[[ranking.models]]
model_id = "p/beta"
canonical_id = "canon/beta"
account_ref = "acct-1"
evaluation_setup = "setup-v1"
input_per_mtok = 1.0
output_per_mtok = 2.0
"#,
        )
        .unwrap()
    }

    fn snapshot(cfg: &Config, use_case: UseCase, policy: SelectionPolicy) -> Snapshot {
        let offerings = super::super::provider::from_config(cfg).unwrap();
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
            .map(|(offering, value)| EvaluationEvidence {
                subject: EvidenceSubject::for_offering(offering),
                use_case,
                source: "suite".into(),
                source_kind: EvidenceSourceKind::LocalEvaluation,
                recipe_version: "v1".into(),
                measurements: Measurements {
                    quality: Some(Score {
                        value,
                        uncertainty: Some(2.0),
                    }),
                    samples: 30,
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
                observed_at_unix: 100,
                confidence: Confidence::High,
            })
            .collect();
        let rules = SelectionRules {
            use_case,
            policy,
            pool: Pool::Ondemand,
            source: "suite".into(),
            recipe_version: "v1".into(),
            workload_version: "w1".into(),
            now: 105,
            max_evidence_age_secs: 60,
            max_price_age_secs: 60,
            min_samples: 10,
            quality_floor: 50.0,
            quality_gap: 5.0,
            max_task_usd: 1.0,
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
        Snapshot::build(&candidates, &rules).unwrap()
    }

    #[test]
    fn resolves_policy_order_and_fails_closed() {
        let cfg = config();
        let best = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        let cheap = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Cheap);
        let table = RouteTable::build(&cfg, &[best.clone(), cheap]).unwrap();
        // best: quality order alpha(88) > beta(78); cheap: price order beta < alpha
        let entry = table
            .resolve(&TaskRoute::parse("arouter-coding-best").unwrap())
            .unwrap();
        assert_eq!(entry.model_ids, vec!["p/alpha", "p/beta"]);
        assert_eq!(entry.pool, Pool::Ondemand);
        let entry = table
            .resolve(&TaskRoute::parse("arouter-coding-cheap").unwrap())
            .unwrap();
        assert_eq!(entry.model_ids, vec!["p/beta", "p/alpha"]);
        // top-model alias resolves through general/best? no general snapshot → unknown
        assert!(table
            .resolve(&TaskRoute::parse("arouter-top-model").unwrap())
            .is_none());
        assert!(table
            .resolve(&TaskRoute::parse("arouter-reasoning-best").unwrap())
            .is_none());
        assert_eq!(table.routes().count(), 2);

        // duplicate route rejected
        let again = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        assert!(RouteTable::build(&cfg, &[best, again]).is_err());
        // version mismatch rejected
        let mut stale = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        stale.scoring_version = "old".into();
        assert!(RouteTable::build(&cfg, &[stale]).is_err());
        // unresolvable candidate rejected (offering not in config mappings)
        let mut orphan = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        orphan.selection.candidates[0].offering_id = r#"["p","ghost","x"]"#.into();
        assert!(RouteTable::build(&cfg, &[orphan]).is_err());
    }

    #[test]
    fn filtering_rejects_all_duplicate_routes_independent_of_order() {
        let cfg = config();
        let best = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        let cheap = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Cheap);
        for invalid_duplicate in [false, true] {
            let mut duplicate = best.clone();
            duplicate.selection.candidates.reverse();
            if invalid_duplicate {
                duplicate.scoring_version = "unsupported".into();
            }
            for reverse in [false, true] {
                let mut snapshots = vec![best.clone(), duplicate.clone(), cheap.clone()];
                if reverse {
                    snapshots.reverse();
                }
                let (table, errors) = RouteTable::build_filtering(&cfg, &snapshots);
                assert!(table
                    .resolve(&TaskRoute::parse("arouter-coding-best").unwrap())
                    .is_none());
                assert!(table
                    .resolve(&TaskRoute::parse("arouter-coding-cheap").unwrap())
                    .is_some());
                assert_eq!(table.routes().count(), 1);
                assert_eq!(
                    errors,
                    vec!["ranking: duplicate route coding-best rejected"]
                );
            }
        }
    }

    #[test]
    fn activation_rejects_inconsistent_snapshot_timestamps() {
        let cfg = config();
        let best = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        let cheap = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Cheap);
        for timestamp in [
            0,
            best.created_at_unix - 1,
            best.created_at_unix + 1,
            u64::MAX,
        ] {
            let mut invalid = best.clone();
            invalid.created_at_unix = timestamp;
            // Exercise the persisted representation as well as both builders.
            let invalid: Snapshot =
                serde_json::from_slice(&serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(RouteTable::build(&cfg, std::slice::from_ref(&invalid)).is_err());
            let (table, errors) = RouteTable::build_filtering(&cfg, &[invalid, cheap.clone()]);
            assert!(table
                .resolve(&TaskRoute::parse("arouter-coding-best").unwrap())
                .is_none());
            assert!(table
                .resolve(&TaskRoute::parse("arouter-coding-cheap").unwrap())
                .is_some());
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains("creation time does not match"));
        }
        assert!(RouteTable::build(&cfg, &[best]).is_ok());
    }

    #[test]
    fn activation_enforces_candidate_quality_and_cost_bounds() {
        let cfg = config();
        let best = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        let cheap = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Cheap);
        for (quality, cost) in [
            (49.0, 0.01),
            (101.0, 0.01),
            (f64::NAN, 0.01),
            (f64::INFINITY, 0.01),
            (90.0, -0.01),
            (90.0, 1.01),
            (90.0, f64::NAN),
            (90.0, f64::INFINITY),
        ] {
            let mut invalid = best.clone();
            invalid.selection.candidates[0].conservative_quality = quality;
            invalid.selection.candidates[0].task_usd = cost;
            assert!(RouteTable::build(&cfg, &[invalid.clone()]).is_err());
            let (table, errors) = RouteTable::build_filtering(&cfg, &[invalid, cheap.clone()]);
            assert!(table
                .resolve(&TaskRoute::parse("arouter-coding-best").unwrap())
                .is_none());
            assert!(table
                .resolve(&TaskRoute::parse("arouter-coding-cheap").unwrap())
                .is_some());
            assert_eq!(errors.len(), 1);
        }
        // Boundaries are inclusive; zero cost remains valid when recorded.
        for (quality, cost) in [(50.0, 0.0), (100.0, 1.0)] {
            let mut valid = best.clone();
            valid.selection.candidates[0].conservative_quality = quality;
            valid.selection.candidates[0].task_usd = cost;
            assert!(RouteTable::build(&cfg, &[valid]).is_ok());
        }
    }

    #[test]
    fn fast_activation_rejects_missing_or_invalid_latency() {
        let cfg = config();
        let mut fast = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        fast.rules.policy = SelectionPolicy::Fast;
        for candidate in &mut fast.selection.candidates {
            candidate.latency_ms = Some(100.0);
        }
        assert!(RouteTable::build(&cfg, &[fast.clone()]).is_ok());
        let cheap = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Cheap);
        for latency in [None, Some(-1.0), Some(f64::NAN), Some(f64::INFINITY)] {
            let mut invalid = fast.clone();
            invalid.selection.candidates[0].latency_ms = latency;
            assert!(RouteTable::build(&cfg, &[invalid.clone()]).is_err());
            let (table, errors) = RouteTable::build_filtering(&cfg, &[invalid, cheap.clone()]);
            assert!(table
                .resolve(&TaskRoute::parse("arouter-coding-fast").unwrap())
                .is_none());
            assert!(table
                .resolve(&TaskRoute::parse("arouter-coding-cheap").unwrap())
                .is_some());
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains("requires finite nonnegative latency"));
        }
        fast.selection.candidates.clear();
        assert!(
            RouteTable::build(&cfg, &[fast]).is_ok(),
            "empty routes remain exhausted"
        );
    }

    #[test]
    fn security_and_invalid_rule_snapshots_reject_activation() {
        let cfg = config();
        // build a snapshot whose rules validation would now fail: security
        // use case cannot pass validate_rules, so hand-modify a valid one
        let mut sec = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        sec.rules.use_case = UseCase::SecurityInvestigation;
        assert!(RouteTable::build(&cfg, &[sec]).is_err());
        let mut stale_rules = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        stale_rules.rules.max_evidence_age_secs = 0; // still valid rules
        assert!(RouteTable::build(&cfg, &[stale_rules]).is_ok());
        let mut empty = snapshot(&cfg, UseCase::Coding, SelectionPolicy::Best);
        empty.selection.candidates.clear(); // activated-but-exhausted is fine
        let table = RouteTable::build(&cfg, &[empty]).unwrap();
        assert_eq!(
            table
                .resolve(&TaskRoute::parse("arouter-coding-best").unwrap())
                .unwrap()
                .model_ids,
            Vec::<String>::new()
        );
        // select() still produces the same rejections as validate_rules
        let rules = SelectionRules {
            use_case: UseCase::SecurityInvestigation,
            policy: SelectionPolicy::Best,
            pool: Pool::Ondemand,
            source: "s".into(),
            recipe_version: "v".into(),
            workload_version: "w".into(),
            now: 1,
            max_evidence_age_secs: 1,
            max_price_age_secs: 1,
            min_samples: 1,
            quality_floor: 0.0,
            quality_gap: 1.0,
            max_task_usd: 1.0,
        };
        assert!(select(&[], &rules).is_err());
    }
}
