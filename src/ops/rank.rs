//! Offline CLI input boundary. Bundles are operator-supplied comparison inputs,
//! not access grants. Never read keys, contact providers, or activate snapshots.
use crate::ranking::{
    compute::TaskUsage,
    schema::{EvaluationEvidence, ProviderOffering},
    select::{Candidate, SelectionRules},
    snapshot::Snapshot,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputCandidate {
    pub offering: ProviderOffering,
    pub evidence: EvaluationEvidence,
    pub usage: TaskUsage,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankingInput {
    pub schema_version: u32,
    pub rules: SelectionRules,
    pub candidates: Vec<InputCandidate>,
}
impl RankingInput {
    pub fn build(&self) -> Result<Snapshot, String> {
        if self.schema_version != 1 {
            return Err("unsupported ranking input version".into());
        }
        for c in &self.candidates {
            c.offering.pricing.validate()?;
            c.evidence.validate()?;
            let o = &c.offering;
            if [
                &o.provider,
                &o.account,
                &o.upstream_id,
                &o.variant.canonical_id,
            ]
            .iter()
            .any(|s| s.trim().is_empty())
                || o.pools.is_empty()
            {
                return Err("offering requires identity and pools".into());
            }
            // These identifiers are persisted. Reject URL/auth-spec-shaped
            // account refs rather than accidentally copying legacy credentials.
            if !o
                .account
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err("account reference must be opaque".into());
            }
            if c.usage.profile_version.trim().is_empty()
                || c.usage
                    .other_units
                    .values()
                    .any(|v| !v.is_finite() || *v < 0.0)
            {
                return Err("invalid workload".into());
            }
        }
        let candidates = self
            .candidates
            .iter()
            .map(|c| Candidate {
                offering: &c.offering,
                evidence: &c.evidence,
                usage: &c.usage,
            })
            .collect::<Vec<_>>();
        Snapshot::build(&candidates, &self.rules)
    }
}

pub fn load(path: &std::path::Path) -> anyhow::Result<RankingInput> {
    use std::io::Read;
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= LIMIT, "ranking input exceeds 16 MiB");
    // Do not echo arbitrary input values (which could contain secrets) in errors.
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid ranking input JSON/schema"))
}
