//! Offline snapshot generation and comparison only: no filesystem publication
//! or serving activation. Hashes detect accidental changes, not authenticity.
use super::{
    schema::EvaluationEvidence,
    select::{select, Candidate, Selection, SelectionRules},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const SCHEMA_VERSION: u32 = 2;
/// v2: the `fast` policy ranks on measured latency (`latency_ms` in the
/// selection and evidence); cheap/balanced/best scoring is unchanged.
/// Old v1 snapshots are rejected at activation — rebuild them.
pub const SCORING_VERSION: &str = "controlled-lower-bound-v2";

/// One evidence reference per input offering, including excluded candidates.
/// Stores no prompts, endpoint URLs, credentials, or arbitrary raw artifacts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceReference {
    pub offering_id: String,
    pub variant_key: String,
    pub evidence_digest: String,
    pub source_revision: Option<String>,
    pub artifact_ref: Option<String>,
    pub observed_at_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub schema_version: u32,
    pub scoring_version: String,
    /// Must equal rules.now: freshness and ranking are evaluated at creation.
    pub created_at_unix: u64,
    pub rules: SelectionRules,
    pub evidence: Vec<EvidenceReference>,
    /// Content references for all candidates, including excluded ones. Retain
    /// the input bundle separately to resolve these hashes; no secrets copied.
    pub inputs: Vec<CandidateInputReference>,
    pub selection: Selection,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateInputReference {
    pub offering_id: String,
    pub offering_digest: String,
    pub workload_digest: String,
}

fn digest<T: Serialize>(value: &T) -> Result<String, String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "snapshot serialization failed")?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

impl Snapshot {
    pub fn build(candidates: &[Candidate<'_>], rules: &SelectionRules) -> Result<Self, String> {
        let selection = select(candidates, rules)?;
        let mut evidence = candidates
            .iter()
            .map(|c| {
                let e: &EvaluationEvidence = c.evidence;
                Ok(EvidenceReference {
                    offering_id: c.offering.id(),
                    variant_key: c.offering.variant_key(),
                    evidence_digest: digest(e)?,
                    source_revision: e.provenance.as_ref().map(|p| p.source_revision.clone()),
                    artifact_ref: e.provenance.as_ref().map(|p| p.artifact_ref.clone()),
                    observed_at_unix: e.observed_at_unix,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        evidence.sort_by(|a, b| a.offering_id.cmp(&b.offering_id));
        let mut inputs = candidates
            .iter()
            .map(|c| {
                Ok(CandidateInputReference {
                    offering_id: c.offering.id(),
                    offering_digest: digest(c.offering)?,
                    workload_digest: digest(c.usage)?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        inputs.sort_by(|a, b| a.offering_id.cmp(&b.offering_id));
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            scoring_version: SCORING_VERSION.into(),
            created_at_unix: rules.now,
            rules: rules.clone(),
            evidence,
            inputs,
            selection,
        })
    }

    /// Deterministic for identical inputs including the evaluation timestamp.
    /// This is not a signature or authorization to activate imported data.
    pub fn id(&self) -> Result<String, String> {
        digest(self)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateChange {
    pub offering_id: String,
    pub old_position: Option<usize>,
    pub new_position: Option<usize>,
    pub old_quality: Option<f64>,
    pub new_quality: Option<f64>,
    pub old_task_usd: Option<f64>,
    pub new_task_usd: Option<f64>,
    #[serde(default)]
    pub old_latency_ms: Option<f64>,
    #[serde(default)]
    pub new_latency_ms: Option<f64>,
    pub exclusion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotDiff {
    pub rules_changed: bool,
    pub evidence_changed: bool,
    pub inputs_changed: bool,
    pub exclusions_changed: bool,
    pub candidates: Vec<CandidateChange>,
}

/// Compare only compatible route/pool/scoring versions; other rules may change
/// but are explicitly flagged. Positions are zero-based. Missing candidates
/// are ranking removals, not assertions that a provider model was deleted.
pub fn diff(old: &Snapshot, new: &Snapshot) -> Result<SnapshotDiff, String> {
    if old.schema_version != SCHEMA_VERSION
        || new.schema_version != SCHEMA_VERSION
        || old.scoring_version != SCORING_VERSION
        || new.scoring_version != SCORING_VERSION
        || old.rules.use_case != new.rules.use_case
        || old.rules.policy != new.rules.policy
        || old.rules.pool != new.rules.pool
    {
        return Err("cannot diff incompatible snapshot routes or versions".into());
    }
    let indexed = |s: &Snapshot| {
        s.selection
            .candidates
            .iter()
            .enumerate()
            .map(|(position, c)| (c.offering_id.clone(), (position, c.clone())))
            .collect::<BTreeMap<_, _>>()
    };
    let before = indexed(old);
    let after = indexed(new);
    let ids = before
        .keys()
        .chain(after.keys())
        .collect::<std::collections::BTreeSet<_>>();
    let mut candidates = Vec::new();
    for id in ids {
        let a = before.get(id);
        let b = after.get(id);
        if a == b {
            continue;
        }
        candidates.push(CandidateChange {
            offering_id: id.clone(),
            old_position: a.map(|x| x.0),
            new_position: b.map(|x| x.0),
            old_quality: a.map(|x| x.1.conservative_quality),
            new_quality: b.map(|x| x.1.conservative_quality),
            old_task_usd: a.map(|x| x.1.task_usd),
            new_task_usd: b.map(|x| x.1.task_usd),
            old_latency_ms: a.and_then(|x| x.1.latency_ms),
            new_latency_ms: b.and_then(|x| x.1.latency_ms),
            exclusion: new
                .selection
                .exclusions
                .iter()
                .find(|(excluded, _)| excluded == id)
                .map(|(_, reason)| reason.clone()),
        });
    }
    Ok(SnapshotDiff {
        rules_changed: old.rules != new.rules,
        evidence_changed: old.evidence != new.evidence,
        inputs_changed: old.inputs != new.inputs,
        exclusions_changed: old.selection.exclusions != new.selection.exclusions,
        candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hash_is_stable_and_sensitive_to_content() {
        assert_eq!(
            digest(&vec!["a", "b"]).unwrap(),
            digest(&vec!["a", "b"]).unwrap()
        );
        assert_ne!(
            digest(&vec!["a", "b"]).unwrap(),
            digest(&vec!["b", "a"]).unwrap()
        );
    }
}
