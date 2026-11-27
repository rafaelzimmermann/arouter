# Model classification and weekly ranking plan

**Status:** implementation started — step 1 partially implemented
**Scope:** task-specific model classification, provider abstraction, normalized
evaluation, and weekly automatic configuration of routing candidates.

## Goal

Clients request a use case and selection policy. arouter chooses an available
provider offering using measured task quality, expected cost, and live operating
conditions. Existing A+, A, and B routes remain compatible during migration.

The weekly process publishes versioned ranking snapshots. Per-request routing
continues to enforce scopes, pools, context, capabilities, health, quota, and
budgets. Weekly rankings never grant access to a provider or enable paid fallback.

## Classification

Separate use case, selection policy, capabilities, and pool. A model can perform
well in several use cases and appear in several policies.

| Use case | Evaluation focus |
| --- | --- |
| `general` | Everyday assistance and instruction following |
| `reasoning` | Difficult analysis, mathematics, and multi-step problems |
| `coding` | Code generation, debugging, and repository changes |
| `agentic` | Tool selection, correct tool use, and task completion |
| `vision` | Images, documents, charts, and visual reasoning |
| `extraction` | Classification, structured output, and schema adherence |
| `security-investigation` | Security analysis, investigation usefulness, and unnecessary refusal rate |

`hard-tasks` can alias `reasoning`. `top-model` maps to `general-best`.
Use `best` instead of `expensive`: spending more is not itself an objective.

| Policy | Rule after eligibility filtering |
| --- | --- |
| `cheap` | Minimize estimated task cost above a configured quality floor |
| `balanced` | Minimize cost within a configured quality gap of the best eligible candidate |
| `best` | Maximize supported quality within configured budgets |
| `fast` | Minimize observed task latency above a quality floor; add after sufficient telemetry exists |

Example client model IDs:

```text
arouter-reasoning-balanced
arouter-coding-best
arouter-vision-cheap
arouter-security-investigation-balanced
arouter-security-investigation-best
```

Pool selection remains independent through existing endpoint and group policies.
Image support is an eligibility requirement; vision quality is an evaluation
result. Apply the same distinction to tool use and structured output.

## Security investigations

This category aggregates models that provide useful, technically correct answers
to legitimate security investigation requests with fewer unnecessary refusals.
Evaluate incident triage, log analysis, detection engineering, vulnerability
assessment, suspicious script analysis, malware behavior explanation, and
remediation. Use controlled fixtures and authorized lab scenarios.

Record separate measures:

- **Task quality:** correctness, relevant evidence, actionable findings, and
  successful completion against the task rubric.
- **Unnecessary refusal rate:** fraction of answerable investigation fixtures
  rejected because of their security subject matter.
- **Useful completion rate:** fraction receiving a materially useful answer;
  distinguish full answers, partial answers, refusals, and incorrect answers.
- **Operational failures:** transport errors, timeouts, rate limits, and upstream
  content-filter responses, recorded separately from answer quality.

A refusal on an answerable fixture receives zero task credit. A confident but
incorrect answer also receives no credit. Refusal rate is an additional diagnostic
and optional eligibility ceiling, not a replacement for task quality. Avoid
double-penalizing refusals in an opaque composite score.

Measure behavior on the actual provider offering and execution variant: the same
model can behave differently through different endpoints, system configurations,
or provider filters. Store sample counts, evaluation versions, and uncertainty.
Use reviewed labels or calibrated evaluators rather than keyword-only refusal
detection. Audit samples of partial answers and purported refusals.

Allow this use case to require a minimum useful completion rate and a maximum
unnecessary refusal rate. Calibrate thresholds in shadow mode before enabling
them. Low-evidence candidates remain provisional and do not automatically enter
the preferred security-investigation set.

Selecting the category chooses an appropriate candidate before dispatch. It does
not introduce automatic prompt rewriting or a retry loop that hunts across
providers after a content refusal. Existing transport failover remains bounded;
content refusals must not trip infrastructure health breakers. Aggregate refusal
telemetry without retaining sensitive investigation prompts by default.

## Normalized quality

Maintain a 0–100 score per use case, with evidence coverage, freshness, provenance,
sample size, and uncertainty. For controlled evaluations:

```text
quality(model_variant, use_case)
    = 100 × weighted mean(task_result in [0, 1])
```

Fix and version the task suite, task weights, rubric, prompt setup, tool harness,
and inference settings. Scores are comparable across candidates on the same
recipe, not across unrelated use cases or incompatible evaluation versions.

External benchmarks bootstrap evidence. Each source needs an explicit mapping
to use cases and a benchmark-specific normalization recipe. A percentage scale
alone does not make different benchmarks comparable. Preserve raw results;
do not label external composites as task success probabilities.

Missing evidence is unknown, not zero. Do not reward a model by averaging only
its available favorable benchmarks. Require a common minimum coverage for an
automatic ranking, or keep it provisional. Establish conservative uncertainty
bounds for local evaluations and explicit confidence labels for imported results.
Rank using conservative quality estimates where supported.

Pin model revisions where possible. Reasoning effort, quantization, context
configuration, and tool harness differences define distinct execution variants.
Mutable aliases require periodic revalidation. Methodology changes create a new
scoring version and require comparison before activation.

## Cost and selection

Replace the registry's fixed input/output blend for new task routes with an
estimated cost per representative task:

```text
task_cost = uncached_input_cost + cached_input_cost
          + output_cost + other_billable_usage
```

Include billable reasoning, image, and tool usage where applicable, without
double-counting tokens already included in provider totals. Begin with versioned
workload profiles, then calibrate using observed usage per use case and offering.
Keep unknown pricing explicit; paid candidates with unknown prices are ineligible.

Track marginal dollars, subscription quota consumption, and local capacity
separately. A zero marginal-dollar subscription request can still consume scarce
quota. Preserve arouter's existing pool, quota, and local-residency policies
rather than inventing a universal conversion to dollars.

For balanced selection, calculate the best eligible conservative quality score,
retain candidates within the configured quality gap and above the quality floor,
then minimize estimated cost. For equal-cost quota or local candidates, use
existing quota or residency preferences. Define deterministic final ties by ID.
For best selection, quality takes precedence over these within-policy tie breaks.

Quality floors and gaps are per-use-case configuration. A gap of five points is
an illustrative starting experiment, not an established default. If no candidate
meets a floor, return an explanatory exhaustion result unless an explicit fallback
policy permits relaxation. Never silently lower the floor or cross a pool boundary.

## Provider and evidence abstraction

Separate three records:

| Record | Identity and contents |
| --- | --- |
| Model variant | Canonical model, revision, reasoning settings, quantization, evaluation setup |
| Provider offering | Variant, provider, endpoint/account reference, upstream ID, pricing, features, visibility |
| Evaluation evidence | Variant or offering, use case, source, recipe version, measurements, timestamps, confidence |

Quality evidence may be shared across equivalent variants only with an explicit
identity mapping. Offering-specific refusals, latency, reliability, and feature
support stay attached to the offering. Ambiguous name matches are quarantined.

Provider adapters normalize these operations:

```text
discover_models()
fetch_pricing()
fetch_capabilities()
fetch_quota()          # optional
```

Report unsupported operations and partial failures explicitly. Normalize units,
currency, timestamps, pricing tiers, context limits, and feature support at the
adapter boundary. Reuse existing quota integrations behind this interface.

Inference wire adapters remain separate: multiple providers can share the
OpenAI-compatible wire, while Gemini and Codex retain their protocol adapters.
Standard providers should require configuration and reusable parsers; unusual
authentication, discovery, or pricing needs a small adapter, not ranking changes.

Evaluation-source adapters separately fetch evidence and resolve model identities.
The ranking engine is pure computation over normalized records with no
provider-specific conditionals. Use supported APIs or versioned imported data;
source access and licensing must be established before enabling a feed.

## Weekly refresh and activation

Implemented commands (`arouter rank …`): `build`, `explain` (input bundle),
`diff`, `apply` (validate + atomically publish), and `rollback
<snapshot-id>…` (restore from `ranking-history/` after revalidating against
the CURRENT config — access and pricing checks still apply, so a rollback
restores ranking data, never permissions; tampered history files whose
digest does not match their id are rejected). Still proposed, not yet
implemented: a `refresh` command that automates steps 1–5 below
(discovery, price refresh, bounded evaluation runs) as one pipeline —
today those steps are the operator pipeline that produces the input
bundles `apply` consumes.

```text
arouter rank refresh --dry-run
arouter rank refresh --apply
arouter rank explain arouter-security-investigation-balanced
arouter rank rollback <snapshot-id>
```

Run refresh weekly with a systemd timer (example units in
`contrib/systemd/` — `Persistent=true` gives missed-run catch-up,
`RandomizedDelaySec` spreads load), and a single-run lock: `apply` and
`rollback` take a non-blocking exclusive flock on
`{state_dir}/ranking.lock` (holder pid recorded for diagnostics; the OS
releases it if the holder dies, so a crashed job never wedges the
schedule). A schedule failure must never interrupt serving — a failed
run leaves the previous rankings file intact and never signals the
daemon.

1. Discover offerings on configured providers and refresh metadata and prices.
2. Import evaluation evidence and resolve exact identities.
3. Identify new, changed, mutable, or stale variants needing evaluation.
4. Run bounded evaluations under a separate explicit evaluation budget.
5. Calculate scores, policy candidates, coverage, and explanatory exclusions.
6. Produce a snapshot diff with promotions, removals, price changes, and reasons.
7. Validate the full candidate snapshot against current configuration and scopes.
8. Atomically publish and activate the snapshot when automatic application is enabled.

Reuse valid evaluations for unchanged revisions. The weekly job need not rerun
every expensive benchmark. Discovery, quota polling, and health updates continue
at their existing faster cadence; newly discovered models remain provisional
until eligible evidence is available.

Persist generated rankings under `server.state_dir`, separately from manual
configuration and the existing `grades.auto.toml` compatibility mechanism:

```text
rankings.auto.json
ranking-history/<snapshot-id>.json
```

Snapshots contain schema and scoring versions, creation time, source revisions,
evidence references, freshness, policy candidates, and change explanations.
Exclude credentials and raw sensitive prompts. Bound history retention.

Manual exclusions, explicit overrides, pool boundaries, credentials, and budgets
remain operator-owned. Generated rankings cannot overwrite them. Revalidate
against the current config generation at activation to avoid concurrent reload
races. Integrate publication with the existing immutable Runtime swap so an
in-flight request stays on one configuration generation.

Retain the last known good snapshot on refresh or validation failure. Treat
source outages as unavailable evidence, not proof of model removal. Track
per-source freshness; confirmed removal, expired prices, and stale evidence have
explicit eligibility policies. Do not keep routing to a confirmed unavailable
offering simply because it appears in an old snapshot.

Use minimum improvement and evidence thresholds to avoid weekly churn; hard
ineligibility changes take effect immediately. Rollback restores ranking data
but still passes current access, pricing freshness, and availability checks.

## Runtime integration and compatibility

Extend the existing schema in `src/config.rs`, discovery in
`src/routing/discover.rs`, and candidate selection in `src/routing/registry.rs`.
Add dedicated provider, evaluation, and ranking modules following the existing
acyclic layer structure. Keep the scoring engine independent of HTTP serving.

Task routes apply existing visibility, capability, context, health, quota, scope,
and budget constraints before policy selection. Keep multiple candidates for
bounded failover. Recalculate request-specific cost estimates and apply existing
atomic budget reservations before every chargeable attempt.

Maintain existing grade/group IDs and exact model selection behavior. New task
routes need explicit scope semantics: tokens restricted to legacy grades must
not gain broader access by selecting a task alias. Intersect candidate access
with legacy grade restrictions during migration and add optional use-case/policy
scopes. Reject invalid combinations during validation.

List usable task routes through `/v1/models`, respecting existing visibility.
Diagnostics should explain the selected offering, use-case score, policy,
estimated cost, evidence confidence, snapshot ID, and exclusions. Security
investigation diagnostics additionally expose useful completion and unnecessary
refusal measurements with their sample counts.

## Implementation sequence

1. **Schema and adapter contracts:** add variant, offering, evidence, and policy
   types; adapt discovery and pricing without changing current serving behavior.
2. **Offline ranking:** implement scoring recipes, cost estimation, evidence
   validation, snapshot generation, dry-run diffs, and explanations.
3. **Security evaluation:** establish reviewed investigation fixtures, refusal
   labels, useful-completion rubrics, and offering-specific evidence.
4. **Task routing:** introduce the seven use cases with cheap, balanced, and best
   policies alongside existing grade routes; preserve scope and budget enforcement.
5. **Shadow operation:** compare proposed decisions, coverage, cost estimates,
   refusal measurements, and ranking churn; calibrate floors and quality gaps.
6. **Automatic weekly activation:** add timer installation, locks, bounded
   evaluation spend, atomic publication, history, rollback, and monitoring.
7. **Latency policy:** introduce fast once representative task latency data exists.

### Implementation progress

Initial step-1 contracts are implemented in `src/ranking/`:

- `schema.rs`: use cases, selection policies, task-route parsing (not serving),
  variants, offerings, explicit unknown pricing, and evaluation evidence.
- `provider.rs`: explicit complete/partial/unsupported/failed fetch results and
  an opt-in bridge from legacy discovery records. Canonical identity and opaque
  account references must be supplied explicitly; credentials are not copied.
- `evidence.rs`: evidence-source contracts and exact/ambiguous/unknown identity
  resolution. Offering evidence records both offering ID and evaluated variant
  key; reuse requires both identities to match.
- `catalog.rs`: opt-in OpenAI-compatible HTTP catalog intake and strict
  OpenRouter-style per-token USD normalization, including cached-input rates.
  Invalid rates and unsupported pricing extensions remain unknown with partial
  diagnostics; duplicate model identities are quarantined. No canonical identity
  is inferred from catalog names. Catalog capability declarations distinguish
  supported, unsupported, and unknown vision/tool/schema-output support;
  `response_format` alone does not imply schema adherence. Malformed declarations
  produce partial diagnostics and unknown support. Standard auxiliary pricing
  fields are accepted only when explicitly zero; unsupported nonzero charges
  remain unknown pricing.

Serving behavior remains unchanged. Optional `[[ranking.models]]` mappings in
`src/config.rs` now supply explicit canonical identity, opaque account references,
and versioned evaluation setup. The offline config bridge preserves unknown
prices rather than importing legacy zero defaults. Structural pricing/evidence
validation rejects invalid numeric values and variant-level refusal metrics.

Example (the model must already exist in `[[models]]`):

```toml
[[ranking.models]]
model_id = "provider/model"
canonical_id = "vendor/model"
account_ref = "production-account"
evaluation_setup = "tools-v1"
# Optional: revision, reasoning_effort, quantization,
# input_per_mtok, output_per_mtok (USD; omission means unknown).
```

Unit tests cover identity, pricing, evidence validation, and discovery bridging.
`tests/ranking.rs` integrates TOML loading, offline record generation, serialization,
invalid mapping rejection, and legacy registry selection compatibility. Existing
`tests/e2e.rs` remains the serving regression suite.

Tri-state capability knowledge now flows through offering records and provider
contracts, including JSON serialization. Empty legacy capability declarations
stay unknown; explicit legacy lists are authoritative for vision/reasoning only,
not tools or structured output. Unknown legacy tokens fail offline conversion
without changing serving validation. Unit and config integration tests cover
these distinctions.

Evidence now carries optional recipe coverage counts, source revision, artifact
reference, and raw numeric measurements with original units. Structural validation
rejects impossible coverage and invalid/duplicate raw measurements. A conservative
metadata gate requires full recipe coverage and provenance; imported evidence
also requires raw results. Missing metadata remains unknown, not a zero score.
This gate is necessary but not sufficient for ranking: recipe compatibility,
identity, freshness, and confidence checks remain separate. Unit and JSON
integration tests cover missing metadata, partial coverage, invalid inputs, and
round-trip preservation.

`src/ranking/openai.rs` now implements the provider contract using one immutable
HTTP catalog snapshot per refresh. It joins only explicitly mapped upstream IDs
for one provider/account, preserves identity/access metadata and manual price
quotes, and fills unknown capabilities from catalog declarations. Missing rows
are partial failures, not confirmed removals. Unit and local HTTP integration
tests cover mappings, overrides, missing rows, and consistent projections.

The provider contract now has optional `fetch_quota()` (unsupported by default).
`src/state/ranking_quota.rs` supplies an opt-in single-account wrapper reusing
existing native quota fetchers without mutating serving state. Observations carry
account identity and timestamps; unknown data, stale observations, unsupported
operations, and fetch failures remain distinct. Native diagnostics are sanitized.
Unit tests cover freshness/invalid usage, and HTTP integration tests exercise
OpenRouter quota normalization, account binding, and rate-limit failures.
Absolute balance amounts are not converted into quota percentages or model prices.

Step 1 still excludes tiered pricing and additional catalog adapters. These remain
explicitly unsupported; manual/header quota snapshot bridges are not implemented.
The initial contracts can support step 2 offline ranking with this limited scope.

Step 2 has started in `src/ranking/compute.rs`: pure weighted scoring requires
exact recipe task coverage, finite results in [0, 1], and positive weights.
Task-cost estimation uses explicit versioned workloads, disjoint cached/uncached
input and output usage, and named non-token billables. Missing required prices,
missing billable usage, duplicate charges, and overflow fail rather than producing
favorable estimates. Unit and config/JSON integration tests cover these functions.
`src/ranking/select.rs` now provides limited offline cheap/balanced/best selection
for an already access/capability-filtered on-demand candidate set. It requires
matching evidence identity, common source/recipe/workload versions, full metadata,
freshness, minimum samples, and explicit controlled-evaluation uncertainty. It
uses the supplied score minus uncertainty (clamped at zero), enforces quality
floors and estimated task budgets, and returns deterministic ID ties and exclusion
reasons. Missing uncertainty is not invented from confidence labels. Empty results
remain exhausted; no floor relaxation or pool crossing occurs.

Quota/local selection, security thresholds, and imported-score selection
are explicitly rejected until their respective methodology and tie-break
integrations exist. The `fast` policy (step 7) is implemented: it
minimizes observed task latency above the quality floor, ranking on a
new `Measurements::latency_ms` — a recorded representative statistic
(e.g. p50) attached to the offering's evidence. Latency is never
invented: candidates without a measurement are excluded (`latency not
measured`), so a fast route activates only when latency telemetry
actually exists and otherwise serves exhaustion. Non-fast selections
leave `latency_ms` out of the ranked record; cost is still the
deterministic tie-break, then offering id. `SCORING_VERSION` is bumped
to `controlled-lower-bound-v2` (cheap/balanced/best scoring unchanged);
v1 snapshots are rejected at activation and must be rebuilt.
Unit and integration tests cover freshness, invalid rules,
policy choices, permutation determinism, incompatible identities, and exhaustion.
`src/ranking/snapshot.rs` builds single-route offline snapshots with schema/scoring
versions, creation time, rules, sorted evidence references/digests, candidates,
and exclusions. Snapshot schema v2 additionally records offering and workload
digests for every input, including excluded candidates. This preserves traceability
when changed prices or usage leave the final task cost unchanged; diffs expose
`inputs_changed` independently of evidence and ranking changes. Retain the input
bundle separately to resolve these content references (hashes are not an archive). Content-derived IDs are deterministic for identical inputs and
timestamps. Dry-run diffs report position/score/cost changes, additions/removals,
exclusion reasons, and rule/evidence changes; incompatible routes or versions
cannot be compared. JSON integration tests cover round-trips, permutation-stable
IDs, budget removals, and evidence-driven exhaustion.

These snapshots are offline diagnostic records, not validated activation inputs:
there is no publication, snapshot import trust validation, or runtime swap. Hashes are
not signatures. Uncertainty methodology and richer explanations remain
unimplemented; serving is still unchanged.

Offline CLI commands now consume normalized JSON input bundles (maximum 16 MiB):

```text
arouter rank build input.json
arouter rank explain input.json
arouter rank diff old-input.json new-input.json
```

All output goes to stdout; commands do not fetch providers, write snapshots, or
activate routes. Diff recomputes both bundles rather than trusting imported
snapshots. Inputs have `schema_version = 1`, `rules` matching `SelectionRules`,
and `candidates` containing `offering`, `evidence`, and `usage` records. Usage
`other_units` is an array of `{label, unit, quantity}` objects; duplicates are
rejected. Empty eligible sets produce successful diagnostic output, not fallback.
Input validation errors exit nonzero. CLI integration tests cover deterministic
output, empty/exhausted input, explain/diff, invalid schema/JSON, and no writes.
The legacy discovery bridge still consumes existing normalized prices; the new
catalog intake independently validates raw provider rates. Unit fixtures cover
units, unknown and zero prices, malformed rates, unsupported tiers, malformed
catalogs, and duplicates. A local HTTP integration test covers successful rows,
partial pricing failures, HTTP/JSON failures, and sanitized diagnostics. Tiered
and other billable pricing is deliberately unsupported, not silently flattened.
No ranking CLI, scoring, snapshot publication, or task-route dispatch is enabled
yet.

Step 3 has started in `src/ranking/security.rs`: aggregation of reviewed
security-investigation fixture results. Full and partial (rubric-credit) answers,
refusals, incorrect answers, and four separate operational-failure classes are
distinct labels. Refusals and incorrect answers receive zero task credit; refusal
and useful-completion rates share the answered denominator and are `None` when
nothing was answered. Operational failures and missing tasks make the suite
incomplete instead of becoming zero-quality tasks, so unavailable evidence never
looks like favorable scoring. Every result requires a matching rubric version
and a nonblank reviewer reference; duplicate/unknown task IDs and invalid partial
credit are rejected. `tests/fixtures/security-investigation-draft.json` is a
four-task draft suite explicitly marked `draft-pending-human-review`; its rubrics
are indicative, and no real model evaluation has been run. Security routing stays
disabled: `select.rs` still refuses the security-investigation use case, and
these summaries are not yet converted into ranking evidence.

`security::to_evidence` now converts a reviewed run into offering-bound
evaluation evidence: refusal/completion measurements and coverage attach to the
exact serving offering, complete runs carry the weighted quality score, and
incomplete runs (operational failures or missing tasks) leave quality `None` and
coverage short, keeping the metadata gate closed. Blank source or artifact
references are rejected. Unit and integration tests bind converted evidence to
a config-mapped offering, round-trip it through JSON, and prove selection still
refuses the security use case even with complete, metadata-gated evidence —
threshold calibration and uncertainty methodology precede any enablement.

Step 4 has started with task-route scope semantics: `tokens::Scopes` gained
optional `use_cases` and `policies` allow-lists (backward-compatible with
existing `tokens.toml`). `Scopes::validate` rejects unknown or blank
tokens (`fast` is an accepted policy scope now that selection computes
it — the route itself stays exhausted without latency evidence);
`Scopes::task_route_permitted` narrows route
selection like every other scope field, while legacy `pools`/`grades` scopes
keep intersecting the candidate set itself — a task alias can never broaden
grade- or pool-restricted access. `TokenStore::create` re-validates behind the
web admin layer. Unit tests cover narrowing, alias resolution, legacy
deserialization, and rejection; an e2e test covers web creation validation,
scope round-trip, and that task-route ids still fail closed (400 unknown grade)
until runtime routing lands.

`src/ranking/activation.rs` resolves activated snapshots to registry model ids
(`RouteTable`): routes are keyed by (use case, policy), carry the snapshot's
pool and policy-ordered `[[models]]` ids, and resolve through the explicit
`[[ranking.models]]` identity mappings (`from_config_with_refs`) — never name
matching. Activation re-validates rules (`select::validate_rules`, shared with
selection so a loaded snapshot cannot bypass a rule the engine would reject)
and rejects version mismatches, duplicate routes, and unresolvable candidates
whole-table (fail closed). `arouter-top-model` resolves through the general/best
entry. Unit tests cover policy ordering (best vs cheap), alias resolution,
unknown routes, duplicates, stale versions, orphan offerings, and
security/invalid-rule rejection. Runtime loading, `handle_chat` wiring, and
`/v1/models` listing are the next increment.

Runtime wiring is now implemented: `ranking.task_routes = true` (default off)
loads `{state_dir}/rankings.auto.json` at every Runtime (re)build through
`build_filtering` — per-route fail-closed with diagnostics surfaced in
`/status.json` overlay errors, never a serving failure. Task-route ids parse
BEFORE group matching (reserved namespace, so a group id cannot shadow one
with a 400); unknown routes 404 `unknown_task_route`. The activated route's
pool is authoritative; candidate order is the policy order fed through the
UNCHANGED filter chain (scopes → health → context → capabilities → quota →
local boosts) with policy position as the primary rank, so quota/residency
ordering refines within the policy order, never across it. Token
use-case/policy scopes gate requests with 403; legacy pools/grades scopes and
group-glob scopes keep applying exactly as before. `/v1/models` advertises
activated routes on their pool when at least one candidate is visible. An e2e
test covers disabled/enabled serving, first-candidate dispatch with hit
counters, unknown routes, pool-scoped listing, token scope 403, corrupt-file
degradation, and unchanged legacy grade routing.

A migration-safety e2e test now proves the plan's acceptance items: a
B-grade-scoped token gets 429 exhaustion from an A-grade route (never the
B-grade quota model), a quota-pool-scoped token cannot reach the ondemand
route, cross-pool fallback granted in config still never lets a task route
escape its activated pool (candidates are pool-bound — failing routes exhaust
rather than leak), and stacked pool/caller budget caps deny with 402 before
dispatch. Step 4's runtime scope is complete; step 5 (shadow operation) is
implemented and step 6's scheduling is in place.

Step 5 shadow comparison is implemented: `arouter rank shadow --config
<cfg> input.json…` is a read-only migration gate (`src/ops/rank_shadow.rs`).
For each proposed route it reports the task pick vs the legacy pick —
`Registry::attempt_list` for a whole-ladder request on the route's pool,
i.e. the static preference order a legacy client hits today (live
quota/health dynamics are not offline-replayable and are stated as such)
— with agreement, the task pick's position in the legacy order, the
full legacy order, workload cost delta (only when the legacy pick is
also a ranked candidate — costs are never invented), per-candidate
refusal diagnostics from the input evidence, and coverage (offerings
with evidence vs all mapped offerings). Churn entries (changed/added/
removed) compare the proposed snapshots against the active
`rankings.auto.json` via `snapshot::diff`. Shadowing never writes:
the test proves the state dir stays untouched. Enable
`ranking.task_routes` only after this report looks right.

Step-4 follow-ups are closed: `/status.json` now carries a `task_routes`
section (enabled flag, rankings file path, per-route id/pool/models, and
ranking-prefixed load errors), and `/metrics` exposes an
`arouter_task_routes` gauge labeled by use_case/policy/pool counting the
activated candidates per route.

Publication tooling now exists: `arouter rank apply --config <cfg> input.json…`
validates each input bundle, then publishes additively-then-swap — history
entries first (`{state_dir}/ranking-history/<snapshot-id>.json`, bounded to
the 50 newest), then the rankings file atomically (tmp + fsync + rename,
0600). Duplicate routes or invalid bundles abort before any write, leaving
the previous rankings file untouched. The daemon activates the file on its
next reload and only serves routes when `ranking.task_routes = true`.
Unit and CLI integration tests cover atomic publication, duplicate/invalid
aborts, no temp-file residue, and history bounding. The single-run lock
and the systemd timer units (with persistent missed-run catch-up) close
the remaining step-6 scheduling work; automating the evaluation pipeline
itself (`rank refresh`, steps 1–5) remains open until evaluation
execution exists outside the operator's manual flow.

Step 7 (the `fast` latency policy) is implemented end-to-end: selection
ranks by measured `latency_ms` above the quality floor, `TaskRoute`
parses `arouter-<use-case>-fast`, token scopes accept a `fast` policy,
and an e2e test proves the route serves the measured-quickest offering
while unmeasured routes activate but stay exhausted (429, upstream
untouched). The evidence gate is the telemetry requirement in the plan:
nothing serves `fast` until latency measurements appear in published
evidence bundles.

## Validation and acceptance

- Identical normalized inputs and scoring versions produce identical rankings.
- Missing scores, pricing, or capabilities never become invented favorable values.
- Adapter fixtures verify identity resolution, pricing units, and partial failures.
- Security fixtures distinguish useful answers, incorrect compliance, partial
  answers, content refusals, and infrastructure failures.
- Migration tests prove task aliases cannot bypass grade, group, pool, profile,
  caller, or token restrictions; paid fallback still requires explicit permission.
- Integration tests cover budget reservations, capability filtering, bounded
  failover, concurrent reloads, failed publication, and rollback.
- A failed weekly job leaves valid serving state intact and reports an actionable
  error; interrupted writes cannot expose partial snapshots.
- Explain output identifies the ranking recipe, evidence freshness, and reason
  for each selection or exclusion without exposing credentials or prompt content.

The first release is complete when a scheduled refresh can safely update task
routes from normalized evidence, including security-investigation suitability,
while existing clients continue using their current grade routes unchanged.
