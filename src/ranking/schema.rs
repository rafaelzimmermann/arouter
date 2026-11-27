//! Ranking schema (docs/model-ranking-plan.md §Classification, §Normalized
//! quality, §Cost and selection, §Provider and evidence abstraction): the
//! normalized records the ranking engine computes over. Pure data — no
//! HTTP, no provider conditionals. Adapters (`super::provider`,
//! `super::evidence`) produce these records; the future ranking engine
//! consumes them.
//!
//! Three records are deliberately separate because they change on
//! different schedules and under different owners:
//!
//! | Record | Identity | Changes when |
//! | --- | --- | --- |
//! | [`ModelVariant`] | canonical model + revision + execution settings | a new revision or execution variant appears |
//! | [`ProviderOffering`] | provider + account + upstream id | prices, features, visibility change |
//! | [`EvaluationEvidence`] | subject + use case + source recipe version | a new evaluation runs |
//!
//! Quality evidence may be shared across equivalent variants only via an
//! explicit identity mapping; offering-specific behavior (refusals,
//! latency, reliability, feature support) stays attached to the offering.
//! Unknown pricing is explicit — a paid candidate with unknown prices is
//! ineligible, never silently free (plan §Cost and selection).

use crate::config::{Pool, WireKind};
use serde::{Deserialize, Serialize};

// ───────────────────────── classification ─────────────────────────

/// Task use cases (plan §Classification). A model can perform well in
/// several and hold evidence for each. Use cases are independent of
/// pools, capabilities (eligibility), and selection policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UseCase {
    /// Everyday assistance and instruction following.
    General,
    /// Difficult analysis, mathematics, and multi-step problems.
    Reasoning,
    /// Code generation, debugging, and repository changes.
    Coding,
    /// Tool selection, correct tool use, and task completion.
    Agentic,
    /// Images, documents, charts, and visual reasoning.
    Vision,
    /// Classification, structured output, and schema adherence.
    Extraction,
    /// Security analysis, investigation usefulness, and unnecessary
    /// refusal rate (plan §Security investigations).
    SecurityInvestigation,
}

impl UseCase {
    pub const ALL: [UseCase; 7] = [
        UseCase::General,
        UseCase::Reasoning,
        UseCase::Coding,
        UseCase::Agentic,
        UseCase::Vision,
        UseCase::Extraction,
        UseCase::SecurityInvestigation,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            UseCase::General => "general",
            UseCase::Reasoning => "reasoning",
            UseCase::Coding => "coding",
            UseCase::Agentic => "agentic",
            UseCase::Vision => "vision",
            UseCase::Extraction => "extraction",
            UseCase::SecurityInvestigation => "security-investigation",
        }
    }

    /// Parse a use case token. `hard-tasks` is a documented alias for
    /// `reasoning` (plan §Classification).
    pub fn parse(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("hard-tasks") {
            return Some(UseCase::Reasoning);
        }
        Self::ALL
            .into_iter()
            .find(|u| u.as_str().eq_ignore_ascii_case(s))
    }
}

impl std::fmt::Display for UseCase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Selection policy applied after eligibility filtering (plan
/// §Classification): cheap minimizes estimated task cost above a quality
/// floor, balanced minimizes cost within a quality gap of the best
/// eligible candidate, best maximizes supported quality within budgets,
/// and fast minimizes observed task latency above a quality floor.
/// `fast` candidates require an explicit `latency_ms` measurement in
/// their evidence (implementation step 7): without one the candidate is
/// excluded, so a fast route activates only when latency telemetry
/// actually exists and stays exhausted otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SelectionPolicy {
    Cheap,
    Balanced,
    Best,
    Fast,
}

impl SelectionPolicy {
    pub const ALL: [SelectionPolicy; 4] = [
        SelectionPolicy::Cheap,
        SelectionPolicy::Balanced,
        SelectionPolicy::Best,
        SelectionPolicy::Fast,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            SelectionPolicy::Cheap => "cheap",
            SelectionPolicy::Balanced => "balanced",
            SelectionPolicy::Best => "best",
            SelectionPolicy::Fast => "fast",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(s))
    }
}

impl std::fmt::Display for SelectionPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A parsed client task-route id: `arouter-<use-case>-<policy>` (plan
/// §Classification). Parsing only recognizes the route — it grants
/// nothing: per-request routing still applies scopes, pools, context,
/// capabilities, health, quota, and budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskRoute {
    pub use_case: UseCase,
    pub policy: SelectionPolicy,
}

impl TaskRoute {
    /// Parse `arouter-<use-case>-<policy>` — e.g.
    /// `arouter-reasoning-balanced`, `arouter-security-investigation-best`
    /// — plus the documented alias `arouter-top-model` → general/best
    /// (plan: `top-model` maps to `general-best`; `best` is used instead
    /// of `expensive` because spending more is not itself an objective).
    ///
    /// Returns `None` for non-task ids and unknown tokens. `fast` routes
    /// parse like any other policy; whether one is SERVED still depends
    /// on an activated snapshot whose candidates carried latency
    /// evidence — otherwise the request fails closed like an unknown
    /// route.
    pub fn parse(model_id: &str) -> Option<Self> {
        let id = model_id.trim();
        if id.eq_ignore_ascii_case("arouter-top-model") {
            return Some(Self {
                use_case: UseCase::General,
                policy: SelectionPolicy::Best,
            });
        }
        let rest = id.strip_prefix("arouter-")?;
        for policy in SelectionPolicy::ALL {
            if let Some(use_case) = rest.strip_suffix(&format!("-{}", policy.as_str())) {
                if let Some(use_case) = UseCase::parse(use_case) {
                    return Some(Self { use_case, policy });
                }
            }
        }
        None
    }
}

impl std::fmt::Display for TaskRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "arouter-{}-{}", self.use_case, self.policy)
    }
}

// ───────────────────────── model variant ─────────────────────────

/// The canonical model identity being evaluated or offered (plan §Provider
/// and evidence abstraction). Reasoning effort, quantization, context
/// configuration, and tool-harness differences define distinct execution
/// variants; revisions are pinned where possible and mutable aliases
/// require periodic revalidation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelVariant {
    /// Canonical, provider-agnostic model spelling (e.g. `zai/glm-5.3`).
    pub canonical_id: String,
    /// Pinned revision when the provider exposes one. `None` marks a
    /// mutable alias — its evidence ages with the alias, not with the
    /// recipe.
    pub revision: Option<String>,
    /// Reasoning-effort setting when it defines a distinct execution
    /// variant (`low` / `medium` / `high`).
    pub reasoning_effort: Option<String>,
    /// Quantization label for local execution variants (e.g. `iq1_m`).
    pub quantization: Option<String>,
    /// Context configuration when it defines a distinct variant.
    pub context_tokens: Option<u64>,
    /// Versioned prompt/tool harness/inference setup. Unknown for legacy
    /// discoveries; explicit mappings must supply it before sharing evidence.
    pub evaluation_setup: Option<String>,
}

impl ModelVariant {
    /// A variant identified only by its canonical id — the bridge default
    /// for config/discovery models (no revision pinned).
    pub fn plain(canonical_id: &str) -> Self {
        Self {
            canonical_id: canonical_id.to_string(),
            ..Self::default()
        }
    }

    /// Pinned to an exact revision.
    pub fn is_pinned(&self) -> bool {
        self.revision.is_some()
    }

    /// Deterministic variant identity key. Evidence may be shared across
    /// offerings whose variants carry the same key (via an explicit
    /// identity mapping from the evaluation source); different keys never
    /// share. The format is part of the snapshot schema version — changing
    /// it is a methodology change requiring a new scoring version.
    pub fn key(&self) -> String {
        // JSON escaping and explicit nulls avoid delimiter collisions.
        serde_json::to_string(self).expect("variant contains only JSON-safe fields")
    }
}

// ───────────────────────── pricing ─────────────────────────

/// A non-token billable the provider charges on a route (per image, per
/// tool call, …). Folded into task-cost estimation by the ranking engine
/// without double-counting tokens already included in provider totals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillableItem {
    /// What is billed (e.g. `per-image-input`, `per-tool-call`).
    pub label: String,
    /// Unit the price applies to (e.g. `request`, `image`, `minute`).
    pub unit: String,
    /// Price per unit in [`Pricing::currency`].
    pub price: f64,
}

/// Normalized pricing for one offering (plan §Cost and selection). Units
/// are normalized at the adapter boundary to $ per million tokens and one
/// explicit currency. Unknown prices stay unknown — they are never
/// invented as favorable (free) values, and paid-pool decisions treat
/// incomplete pricing as ineligible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pricing {
    /// ISO currency code; adapters normalize to a single currency per
    /// record (default `USD`).
    pub currency: String,
    /// Price per million uncached input tokens.
    pub uncached_input_per_mtok: Option<f64>,
    /// Price per million cached input tokens; `None` = no distinct cached
    /// rate is published.
    pub cached_input_per_mtok: Option<f64>,
    /// Price per million output tokens (billable reasoning tokens are
    /// included here where the provider bills them as output).
    pub output_per_mtok: Option<f64>,
    /// Non-token billables (see [`BillableItem`]).
    pub other_billable: Vec<BillableItem>,
    /// When the prices were observed (unix seconds); `None` for
    /// static/manual prices with no freshness to track.
    pub observed_at_unix: Option<u64>,
}

impl Default for Pricing {
    fn default() -> Self {
        Self {
            currency: "USD".to_string(),
            uncached_input_per_mtok: None,
            cached_input_per_mtok: None,
            output_per_mtok: None,
            other_billable: Vec::new(),
            observed_at_unix: None,
        }
    }
}

impl Pricing {
    /// Validate published rates without requiring complete price coverage.
    /// Unknown is valid metadata, but not paid-eligible.
    pub fn validate(&self) -> Result<(), String> {
        if self.currency.len() != 3 || !self.currency.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err("pricing: currency must be a three-letter uppercase code".into());
        }
        for value in [
            self.uncached_input_per_mtok,
            self.cached_input_per_mtok,
            self.output_per_mtok,
        ]
        .into_iter()
        .flatten()
        .chain(self.other_billable.iter().map(|i| i.price))
        {
            if !value.is_finite() || value < 0.0 {
                return Err("pricing: rates must be finite and nonnegative".into());
            }
        }
        if self
            .other_billable
            .iter()
            .any(|i| i.label.trim().is_empty() || i.unit.trim().is_empty())
        {
            return Err("pricing: billable items require a label and unit".into());
        }
        Ok(())
    }

    /// All prices unknown. Explicit, not zero: an unknown price makes a
    /// paid candidate ineligible rather than free.
    pub fn unknown() -> Self {
        Self::default()
    }

    /// No price component is known at all.
    pub fn is_unknown(&self) -> bool {
        self.uncached_input_per_mtok.is_none()
            && self.cached_input_per_mtok.is_none()
            && self.output_per_mtok.is_none()
            && self.other_billable.is_empty()
    }

    /// Eligible for a paid-pool cost decision: the token rates the
    /// existing cost model needs are both known.
    pub fn complete_for_paid(&self) -> bool {
        let valid = |v: f64| v.is_finite() && v >= 0.0;
        self.validate().is_ok()
            && self.currency == "USD"
            && self.uncached_input_per_mtok.is_some_and(valid)
            && self.output_per_mtok.is_some_and(valid)
            && self.cached_input_per_mtok.is_none_or(valid)
            && self.other_billable.iter().all(|item| valid(item.price))
    }

    /// From the existing $/Mtok (input, output) pair used by config and
    /// discovery — those sources declare no distinct cached rate.
    pub fn from_costs(cost_in: f64, cost_out: f64) -> Self {
        Self {
            uncached_input_per_mtok: Some(cost_in),
            output_per_mtok: Some(cost_out),
            ..Self::default()
        }
    }
}

// ───────────────────────── provider offering ─────────────────────────

/// Provider declarations only, never name-based inference or quality scores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Support {
    Supported,
    Unsupported,
    #[default]
    Unknown,
}

/// Unknown is distinct from an explicit negative declaration. Missing fields
/// deserialize as unknown; misspelled fields are rejected rather than ignored.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OfferingCapabilities {
    pub vision: Support,
    pub reasoning: Support,
    pub tools: Support,
    pub structured_output: Support,
}

impl OfferingCapabilities {
    /// Legacy config only defines vision and reasoning. A nonempty list is
    /// authoritative for those flags, but says nothing about tools or schemas.
    /// Unknown legacy tokens fail closed in offline metadata conversion.
    pub fn from_legacy(tokens: &[String]) -> Result<Self, String> {
        if tokens.is_empty() {
            return Ok(Self::default());
        }
        let mut result = Self {
            vision: Support::Unsupported,
            reasoning: Support::Unsupported,
            ..Self::default()
        };
        for token in tokens {
            match token.trim().to_ascii_lowercase().as_str() {
                "vision" => result.vision = Support::Supported,
                "reasoning" => result.reasoning = Support::Supported,
                _ => return Err("ranking: unknown legacy capability declaration".into()),
            }
        }
        Ok(result)
    }
}

/// One buyable route to a variant (plan §Provider and evidence
/// abstraction): a provider, through one endpoint/account, under one
/// upstream id. Offering-specific refusals, latency, reliability, and
/// feature support attach here, not to the variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderOffering {
    /// The canonical variant being offered.
    pub variant: ModelVariant,
    /// Registry provider prefix (the id part before `/`).
    pub provider: String,
    /// Operator-owned opaque endpoint/account reference. Never store URLs
    /// containing credentials, resolved keys, or auth specs here (legacy
    /// auth specs may contain `key:LITERAL`).
    pub account: String,
    /// Model name sent on the wire to this provider.
    pub upstream_id: String,
    /// Inference wire for dispatch (many providers share the
    /// OpenAI-compatible wire; Codex and Gemini keep their protocol
    /// adapters — inference wire adapters are separate from these catalog
    /// adapters).
    pub wire: WireKind,
    /// Normalized pricing; unknown stays explicit.
    pub pricing: Pricing,
    /// Eligibility capabilities. Image support is eligibility here;
    /// vision *quality* is an evaluation result, never a flag (plan
    /// §Classification). The same distinction applies to tool use and
    /// structured output.
    pub capabilities: OfferingCapabilities,
    /// Pools the offering may serve (existing pool policy).
    pub pools: Vec<Pool>,
    /// Profile visibility; empty = visible in all profiles.
    pub profiles: Vec<String>,
}

impl ProviderOffering {
    /// Stable offering identity: provider + account + upstream id. Price
    /// and feature refreshes never change it, so evidence and ranking
    /// history can reference offerings across weekly snapshots.
    pub fn id(&self) -> String {
        serde_json::to_string(&(&self.provider, &self.account, &self.upstream_id))
            .expect("offering identity contains only strings")
    }

    /// The variant identity key — evidence sharing goes through this, via
    /// an explicit identity mapping.
    pub fn variant_key(&self) -> String {
        self.variant.key()
    }
}

// ───────────────────────── evaluation evidence ─────────────────────────

/// What an evidence record measured: a variant (shareable across
/// equivalent offerings) or one specific offering (behavior attached to
/// the endpoint, account, or provider filter that served it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceSubject {
    /// Variant identity key ([`ModelVariant::key`]).
    Variant(String),
    /// Offering identity plus the exact execution variant evaluated.
    Offering {
        offering_id: String,
        variant_key: String,
    },
}

/// Where a piece of evidence came from (plan §Normalized quality).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceSourceKind {
    /// arouter-run evaluation suite: fixed and versioned task set, task
    /// weights, rubric, prompt setup, tool harness, and inference
    /// settings. Scores are comparable across candidates on the same
    /// recipe.
    LocalEvaluation,
    /// Imported external benchmark: requires an explicit mapping to use
    /// cases and a benchmark-specific normalization recipe. Raw results
    /// are preserved; external composites are never relabeled as task
    /// success probabilities.
    ImportedBenchmark,
}

/// Explicit confidence label for evidence (plan §Normalized quality:
/// conservative uncertainty bounds for local evaluations, explicit
/// confidence labels for imported results).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

impl Confidence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Medium => "medium",
            Confidence::Low => "low",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Confidence::High, Confidence::Medium, Confidence::Low]
            .into_iter()
            .find(|c| c.as_str().eq_ignore_ascii_case(s))
    }
}

impl std::fmt::Display for Confidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A normalized 0–100 quality score with its uncertainty.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Score {
    /// Point estimate in 0–100 (100 × weighted mean task result for
    /// controlled evaluations).
    pub value: f64,
    /// ± uncertainty where the recipe defines one; `None` = unquantified
    /// (ranking then falls back to conservative confidence labels).
    pub uncertainty: Option<f64>,
}

/// The measurements one evidence record carries (plan §Security
/// investigations): task quality, refusal behavior, useful completion,
/// and operational failures are separate measures — refusals are never
/// double-penalized inside an opaque composite score.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Measurements {
    /// Normalized 0–100 task quality for the use case, when the recipe
    /// produced one. Missing evidence is unknown, not zero.
    pub quality: Option<Score>,
    /// Number of scored tasks behind `quality`; 0 with `Some(quality)` is
    /// an imported composite, kept distinguishable from controlled runs.
    pub samples: usize,
    /// Fraction of answerable fixtures refused for their security
    /// subject matter (0–1). A diagnostic and optional eligibility
    /// ceiling — not a replacement for task quality. `None` when the use
    /// case does not measure refusals.
    pub unnecessary_refusal_rate: Option<f64>,
    /// Fraction of fixtures receiving a materially useful answer (0–1);
    /// full, partial, refusal, and incorrect answers are distinguished in
    /// the fixture labels. `None` when unmeasured.
    pub useful_completion_rate: Option<f64>,
    /// Representative observed task latency in milliseconds for the
    /// `fast` policy (implementation step 7): a recorded statistic of the
    /// measured tasks (e.g. p50), not a promise or a benchmark-invented
    /// number. Carried per evidence record so it stays attached to the
    /// offering and refreshes with the same cadence; `None` when the use
    /// case does not measure latency — a `fast` selection treats such
    /// candidates as unmeasured (excluded, never zero).
    pub latency_ms: Option<f64>,
    /// Operational failures — transport errors, timeouts, rate limits,
    /// upstream content-filter responses — recorded separately from
    /// answer quality, never folded into it.
    pub operational_failures: usize,
}

/// Coverage under the versioned recipe. Counts describe required task/benchmark
/// units, not successful answers; failed answers still count as evaluated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceCoverage {
    pub evaluated: u64,
    pub required: u64,
}

/// Traceability without raw prompts or credentials. References are operator-owned
/// artifact identifiers, not authenticated URLs. Raw results preserve original
/// numeric benchmark measurements and units, not a claimed task probability.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceProvenance {
    pub source_revision: String,
    pub artifact_ref: String,
    pub raw_results: Vec<RawMeasurement>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawMeasurement {
    pub metric: String,
    pub value: f64,
    pub unit: String,
}

/// One measurement record: a subject's measured behavior in one use case,
/// under one versioned recipe, from one source, at one time (plan
/// §Provider and evidence abstraction). Evidence is immutable once
/// recorded; re-measuring writes a new record with a new timestamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationEvidence {
    /// What was measured — variant or offering.
    pub subject: EvidenceSubject,
    /// The use case the recipe targets.
    pub use_case: UseCase,
    /// Source id (e.g. `arouter-security-investigation-suite`).
    pub source: String,
    /// Where the evidence came from — controlled run or import.
    pub source_kind: EvidenceSourceKind,
    /// Version of the task suite, weights, rubric, and normalization
    /// recipe. Scores are comparable across candidates on the same
    /// recipe, never across incompatible versions.
    pub recipe_version: String,
    /// The measurements themselves.
    pub measurements: Measurements,
    /// Missing metadata remains unknown; it cannot establish ranking eligibility.
    #[serde(default)]
    pub coverage: Option<EvidenceCoverage>,
    #[serde(default)]
    pub provenance: Option<EvidenceProvenance>,
    /// When the evidence was produced (unix seconds) — freshness input
    /// for the weekly refresh.
    pub observed_at_unix: u64,
    /// Explicit confidence label.
    pub confidence: Confidence,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_knowledge_roundtrips_without_inventing_support() {
        let unknown: OfferingCapabilities = serde_json::from_str("{}").unwrap();
        assert_eq!(unknown, OfferingCapabilities::default());
        let declared = OfferingCapabilities::from_legacy(&["vision".into()]).unwrap();
        assert_eq!(declared.vision, Support::Supported);
        assert_eq!(declared.reasoning, Support::Unsupported);
        assert_eq!(declared.tools, Support::Unknown);
        assert_eq!(declared.structured_output, Support::Unknown);
        let json = serde_json::to_string(&declared).unwrap();
        assert_eq!(
            serde_json::from_str::<OfferingCapabilities>(&json).unwrap(),
            declared
        );
        assert!(OfferingCapabilities::from_legacy(&["visoin".into()]).is_err());
        assert!(serde_json::from_str::<OfferingCapabilities>(r#"{"visoin":"supported"}"#).is_err());
        assert!(serde_json::from_str::<OfferingCapabilities>("0").is_err());
    }

    #[test]
    fn use_case_roundtrip_and_alias() {
        for u in UseCase::ALL {
            assert_eq!(UseCase::parse(u.as_str()), Some(u));
            assert_eq!(UseCase::parse(&u.as_str().to_uppercase()), Some(u));
        }
        // documented alias
        assert_eq!(UseCase::parse("hard-tasks"), Some(UseCase::Reasoning));
        assert_eq!(UseCase::parse("top-model"), None);
        assert_eq!(UseCase::parse(""), None);
        // kebab-case serialization for snapshots
        let s = serde_json::to_string(&UseCase::SecurityInvestigation).unwrap();
        assert_eq!(s, "\"security-investigation\"");
        assert_eq!(
            serde_json::from_str::<UseCase>(&s).unwrap(),
            UseCase::SecurityInvestigation
        );
    }

    #[test]
    fn policy_roundtrip() {
        for p in SelectionPolicy::ALL {
            assert_eq!(SelectionPolicy::parse(p.as_str()), Some(p));
        }
        assert_eq!(SelectionPolicy::parse("expensive"), None);
        assert_eq!(SelectionPolicy::parse(""), None);
    }

    #[test]
    fn task_route_parse_and_display() {
        let cases = [
            (
                "arouter-reasoning-balanced",
                UseCase::Reasoning,
                SelectionPolicy::Balanced,
            ),
            (
                "arouter-coding-best",
                UseCase::Coding,
                SelectionPolicy::Best,
            ),
            (
                "arouter-security-investigation-balanced",
                UseCase::SecurityInvestigation,
                SelectionPolicy::Balanced,
            ),
            (
                "arouter-vision-cheap",
                UseCase::Vision,
                SelectionPolicy::Cheap,
            ),
        ];
        for (id, uc, pol) in cases {
            let r = TaskRoute::parse(id).unwrap_or_else(|| panic!("{id}"));
            assert_eq!((r.use_case, r.policy), (uc, pol));
            assert_eq!(r.to_string(), id);
        }
        // documented alias: top-model → general-best
        let r = TaskRoute::parse("arouter-top-model").unwrap();
        assert_eq!(
            (r.use_case, r.policy),
            (UseCase::General, SelectionPolicy::Best)
        );
    }

    #[test]
    fn task_route_parses_all_policies_and_rejects_garbage() {
        // fast parses now (step 7): serving still requires an activated
        // snapshot with measured latency evidence
        let fast = TaskRoute::parse("arouter-general-fast").unwrap();
        assert_eq!(fast.policy, SelectionPolicy::Fast);
        // unknown tokens, missing prefix, bare use case
        assert!(TaskRoute::parse("arouter-telepathy-best").is_none());
        assert!(TaskRoute::parse("reasoning-balanced").is_none());
        assert!(TaskRoute::parse("zai/glm-5.3").is_none());
        assert!(TaskRoute::parse("").is_none());
        // `expensive` is deliberately not a policy name
        assert!(TaskRoute::parse("arouter-coding-expensive").is_none());
    }

    #[test]
    fn variant_key_distinguishes_execution_settings() {
        let base = ModelVariant::plain("zai/glm-5.3");
        assert_eq!(
            serde_json::from_str::<ModelVariant>(&base.key()).unwrap(),
            base
        );
        assert!(!base.is_pinned());

        let pinned = ModelVariant {
            revision: Some("2026-10-01".into()),
            ..base.clone()
        };
        assert!(pinned.is_pinned());
        assert_ne!(pinned.key(), base.key());

        // effort, quantization, context each define a distinct variant
        let eff = ModelVariant {
            reasoning_effort: Some("high".into()),
            ..base.clone()
        };
        let q = ModelVariant {
            quantization: Some("iq1_m".into()),
            ..base.clone()
        };
        let ctx = ModelVariant {
            context_tokens: Some(131072),
            ..base.clone()
        };
        let all = ModelVariant {
            canonical_id: base.canonical_id.clone(),
            revision: Some("r1".into()),
            reasoning_effort: Some("high".into()),
            quantization: Some("iq1_m".into()),
            context_tokens: Some(131072),
            evaluation_setup: Some("harness-v1".into()),
        };
        let keys = [
            base.key(),
            pinned.key(),
            eff.key(),
            q.key(),
            ctx.key(),
            all.key(),
        ];
        for (i, a) in keys.iter().enumerate() {
            for b in keys.iter().skip(i + 1) {
                assert_ne!(a, b);
            }
        }
        assert_eq!(
            serde_json::from_str::<ModelVariant>(&all.key()).unwrap(),
            all
        );
        assert_ne!(
            ModelVariant::plain("zai/glm-5.3|rev=2026-10-01").key(),
            pinned.key()
        );
        // equal settings → equal keys (deterministic)
        assert_eq!(ModelVariant::plain("zai/glm-5.3").key(), base.key());
    }

    #[test]
    fn pricing_unknown_is_explicit() {
        let p = Pricing::unknown();
        assert!(p.is_unknown());
        assert!(
            !p.complete_for_paid(),
            "unknown prices are never paid-eligible"
        );
        assert_eq!(p.currency, "USD");

        let known = Pricing::from_costs(0.2, 0.6);
        assert!(!known.is_unknown());
        assert!(known.complete_for_paid());
        assert_eq!(known.uncached_input_per_mtok, Some(0.2));
        assert_eq!(known.output_per_mtok, Some(0.6));
        // a distinct cached rate is optional and independent
        assert!(known.cached_input_per_mtok.is_none());

        // partial pricing: output known, input not → still ineligible
        let partial = Pricing {
            output_per_mtok: Some(1.0),
            ..Pricing::unknown()
        };
        assert!(!partial.is_unknown());
        assert!(!partial.complete_for_paid());
    }

    #[test]
    fn offering_identity_separates_account_and_variant() {
        let mut o = ProviderOffering {
            variant: ModelVariant::plain("zai/glm-5.3"),
            provider: "zai".into(),
            account: "https://api.z.ai|env:ZAI_API_KEY".into(),
            upstream_id: "glm-5.3".into(),
            wire: WireKind::OpenAi,
            pricing: Pricing::from_costs(0.2, 0.6),
            capabilities: OfferingCapabilities::default(),
            pools: vec![Pool::Quota],
            profiles: vec![],
        };
        let id = o.id();
        assert_eq!(serde_json::from_str::<Vec<String>>(&id).unwrap().len(), 3);
        assert_eq!(o.variant_key(), ModelVariant::plain("zai/glm-5.3").key());

        // same variant through a second account: distinct offering
        let second = ProviderOffering {
            account: "https://api.z.ai|env:ZAI_API_KEY_2".into(),
            ..o.clone()
        };
        assert_ne!(o.id(), second.id());
        assert_eq!(o.variant_key(), second.variant_key());

        // pricing/feature changes never change identity
        o.pricing = Pricing::unknown();
        o.pools = vec![Pool::Ondemand];
        assert_eq!(o.id(), id);
    }

    #[test]
    fn evidence_json_roundtrip() {
        let ev = EvaluationEvidence {
            subject: EvidenceSubject::Variant("zai/glm-5.3|rev=r1".into()),
            use_case: UseCase::SecurityInvestigation,
            source: "arouter-security-investigation-suite".into(),
            source_kind: EvidenceSourceKind::LocalEvaluation,
            recipe_version: "sec-v2".into(),
            measurements: Measurements {
                quality: Some(Score {
                    value: 82.0,
                    uncertainty: Some(4.0),
                }),
                samples: 48,
                unnecessary_refusal_rate: Some(0.06),
                useful_completion_rate: Some(0.9),
                operational_failures: 1,
                latency_ms: None,
            },
            coverage: None,
            provenance: None,
            observed_at_unix: 1760000000,
            confidence: Confidence::High,
        };
        let s = serde_json::to_string(&ev).unwrap();
        assert!(s.contains("\"security-investigation\""));
        let back: EvaluationEvidence = serde_json::from_str(&s).unwrap();
        assert_eq!(back, ev);
        // missing evidence is unknown, not zero — defaults deserialize clean
        let empty: EvaluationEvidence = serde_json::from_str(
            &serde_json::to_string(&EvaluationEvidence {
                subject: EvidenceSubject::Offering {
                    offering_id: "p/a/m".into(),
                    variant_key: ModelVariant::plain("m").key(),
                },
                use_case: UseCase::Coding,
                source: "s".into(),
                source_kind: EvidenceSourceKind::ImportedBenchmark,
                recipe_version: "v1".into(),
                measurements: Measurements::default(),
                coverage: None,
                provenance: None,
                observed_at_unix: 1,
                confidence: Confidence::Low,
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(empty.measurements.quality, None);
        assert_eq!(empty.measurements.samples, 0);
        assert_eq!(empty.confidence, Confidence::Low);
        assert_eq!(Confidence::parse("HIGH"), Some(Confidence::High));
    }
}
