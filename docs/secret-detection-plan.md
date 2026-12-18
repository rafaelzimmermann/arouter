# Secret detection for model requests

**Status** — Implemented (T1–T12 complete; see §Task breakdown and
`docs/secret-detection-evaluation.md` for measured results). Remaining
rollout item: dashboard counts and administrative settings, tracked for
the web-console work.

**Strategy** — The default handling of a detected credential is now
**redaction**, not rejection: `[security] strategy = "redact"` (the
default) replaces every matched secret with a `[REDACTED]` placeholder
and forwards the sanitized request; `strategy = "block"` keeps the
original reject-with-400 behavior including the trusted-local exemption
matrix. Redaction is per-secret (the exact matched credential, never the
surrounding message), so the rest of the payload — prompts, tool calls,
conversation history — is forwarded verbatim. Inspection remains local
and fail-closed in both modes: an incomplete scan is never treated as
clean, and a partially redacted payload is never forwarded.

## Goal

Prevent arouter from sending detected credentials to remote inference providers.
Under the default strategy, replace the credential with a placeholder and forward
the sanitized request; under `block`, reject affected requests with an actionable
error before opening an upstream connection or starting a response stream. Keep
scanning entirely local.

## Request handling

1. In `handle_chat` in `src/serve/proxy/routes.rs`, authenticate and parse
   JSON as usual. Inspect the original payload immediately after parsing,
   before conversion, routing, request tracing or forwarding.
2. Apply the same check to every route variant of OpenAI chat completions
   and Anthropic messages. Include streaming and non-streaming requests.
   Exclude arouter authentication headers and administrative endpoints.
3. Under `block`, reject any request that permits remote routing, including
   automatic and mixed pools. Allow an explicitly local request only when
   local exemptions are enabled and its destination is trusted. Restrict
   that request to trusted local execution for its entire lifetime. Under
   the default `redact` strategy there is nothing to restrict — the
   credential is replaced before routing and the sanitized request flows
   normally (including to remote pools), with `arouter_security_redacted_total`
   counting what was redacted.
4. In `src/serve/proxy/attempt.rs`, check the actual destination before
   every attempt, including retries, redirects and cross-pool fallback.
   Disable automatic HTTP redirect following for restricted requests and
   re-validate every hop against policy. Return a terminal error if a
   restricted request would leave the trusted boundary. Never retry a
   policy rejection.
5. If inspection cannot finish, prevent remote forwarding and return a
   generic error. Never treat an incomplete scan as a clean result.

Before enabling local exemptions, define how operators mark trusted inference
destinations. A route name, loopback address or local bridge that relays to a
remote service cannot establish trust on its own. Treat unknown destinations
as remote.

## Detection rules (Gitleaks-aligned)

Walk nested JSON objects and arrays, checking field names in context and
scanning text values. Cover system and developer prompts, conversation history,
tool arguments and results, pasted code, configuration and metadata. Include
serialized JSON inside tool arguments. Bound scanning work and keep detectors
static and zero-compilation per request.

Detection follows the **Gitleaks v8.30** rule model: every rule extracts the
candidate **secret value** (never matching on a keyword, variable name, or bare
header alone) and runs it through:
1. **Format / prefix / context extraction** (secret group isolation).
2. **Per-rule Shannon entropy floor** so dummy padding (`aaaa…`, `xxxx…`),
   ordinary words (`apikey`, `token`, `string`), and type names never fire.
3. **Global + per-rule allowlists and stopwords** (booleans/nulls, repeated
   single-character runs, `$VAR` / `${VAR}` / `{{…}}` / `%VAR%` / `env:…` /
   `<placeholder>` references, file paths, code identifiers/expressions matching
   `^[A-Za-z_.-]+$` on token/key rules, and placeholder stopwords such as
   `apikey`, `your_api_key`, `example`, `placeholder`, `dummy`).

| Credential | Gitleaks-aligned detection method |
| --- | --- |
| AI provider keys (`api_key`) | OpenAI (`sk-proj-`, `sk-svcacct-`, `sk-admin-`, `T3BlbkFJ`, alphanumeric legacy `sk-`), Anthropic (`sk-ant-`), OpenRouter (`sk-or-v1-`), and GCP/Gemini (`AIza[A-Za-z0-9_-]{35}`) with entropy floors (≥ 3.0–3.5) and example allowlists |
| Cloud credentials (`cloud_credential`) | AWS access key IDs (`AKIA`, `ASIA`, `ABIA`, `ACCA`, `A3T…`, 20 chars, entropy ≥ 3.0, excluding `*EXAMPLE`), AWS Bedrock (`ABSK…`), Azure AD client secrets (`…Q~…`), and cloud secret fields/assignments (`aws_secret_access_key`, `aws_session_token`, `accountkey`) requiring ≥ 24–32 token chars, non-identifier shape, and entropy ≥ 3.3 |
| Access tokens (`token`) | GitHub (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`), GitLab (`glpat-`, `gldt-`, `glrt-`, `glsoat-`, `glft-`, `glffct-`, `glptt-`, `gloas-`), and Slack (`xox[bpare]-`, `xapp-`, `hooks.slack.com/…`) formats with entropy floors (≥ 2.5–3.0) |
| Private keys (`private_key`) | Full PEM / OpenSSH / PGP private-key blocks (`-----BEGIN … PRIVATE KEY( BLOCK)?-----` through `-----END … KEY( BLOCK)?-----`) containing ≥ 64 base64 payload characters with entropy ≥ 3.0 (never bare header literals or `MIIE...` doc stubs) |
| Passwords (`password`) | Populated password fields and config/env assignments (`=` or quoted/YAML `:`), excluding boolean/policy flags (`has_password`, `require_password`, JSON booleans), comparison/path operators (`==`, `::`), code types/expressions (`&str`, `string`, `req.password`), and placeholder stopwords (`apikey`, `password`, `example`, `$PASSWORD`, `<REDACTED>`) |
| Connection strings (`connection_string`) | Credentials embedded in `user:password@host` database URIs, subject to global placeholder/env-ref/stopword allowlists |
| Authorization values (`authorization`) | `Bearer` JWTs (`Bearer eyJ…`), `curl -u user:pass`, header-scoped `Basic <base64>` (valid `user:password` base64), and `Bearer` tokens requiring non-identifier values (not `^[A-Za-z_.-]+$`) with length and entropy floors (≥ 12 chars & entropy ≥ 3.0 in `Authorization` headers; ≥ 16 chars & entropy ≥ 3.3 standalone) |
| Other secrets (`high_entropy`) | Optional Gitleaks `generic-api-key`-style entropy detection (≥ 4.5, 32–256 chars, non-identifier) under secret/token/api-key fields, excluding LLM/pagination metadata fields (`max_tokens`, `prompt_tokens`, `page_token`, `public_key`, `idempotency_key`, etc.) |

Allow ordinary questions about passwords or API keys, code/type definitions,
environment references (`Bearer ${API_TOKEN}`, `$API_KEY`, `env:OPENROUTER_API_KEY`),
placeholder words (`apikey`, `YOUR_API_KEY`, `<REDACTED>`), and source files
discussing PEM headers. Ignore only the placeholder or non-secret token itself
and continue scanning the rest of the text. Keep generic entropy checks off by
default to reduce false positives on hashes, UUIDs and encoded data. Unlabelled
passwords, binary attachments and obfuscated credentials may evade these checks.

### Inspection limits

The scanner caps embedded JSON candidates before parsing (default 1 MiB,
configurable via `[security] max_embedded_json_bytes`).
Larger strings starting with `[` or `{` return an incomplete inspection result,
even when they are prose rather than JSON. Ordinary smaller bracket-leading
prose is scanned as text. Duplicate embedded JSON members also fail closed.
All scan budgets are configurable (`max_scan_bytes`, `max_scan_nodes`,
`max_scan_depth`, `max_embedded_json_bytes`); the rejection log names the
exact cause that tripped.

## Client errors (block strategy only)

Under `block`, return HTTP 400 for detected credentials. Reject the entire request
without silently editing it. For OpenAI clients, use an error like this one.

```json
{
  "error": {
    "type": "secret_detected",
    "code": "secret_detected",
    "message": "Request blocked because it contains a potential API key. Remove or redact the credential and try again.",
    "param": "messages[2].content"
  }
}
```

Current implementation uses generic credential guidance and `param: null` for
OpenAI errors rather than including a location. Scanner locations remain
internal, and no part of the matched credential is ever echoed in a client
error body — the exact match is available on the verdict for gated `--debug`
diagnostics only. T10 must test exact envelopes for incomplete inspection as
well as credential detection.

For Anthropic clients, use the standard top-level `type: error` envelope
with `error.type` set to `invalid_request_error` and the same safe guidance.
Use only known field names and array indices for locations. Omit the location
when it could expose user-supplied keys. Never echo any part of a credential.

## Proposed defaults

Add these settings to `src/config.rs` and document them in `config.example.toml`.

```toml
[security]
enabled = true
strategy = "redact"         # "block" = reject with a 400 secret_detected error
block_local = false           # block strategy only: reject even for trusted local
detect_api_keys = true
detect_passwords = true
detect_private_keys = true
detect_tokens = true
detect_connection_strings = true
detect_high_entropy = false
```

With `strategy = "block"`, `block_local = true` rejects matches even for
trusted local destinations.

## Implementation and rollout

1. Add `src/security/mod.rs`, `scanner.rs`, `patterns.rs`, `policy.rs` and
   `tests.rs`. Implement scanning, configuration and protocol-specific errors.
   Return only the rule category and safe location from the scanner.
2. Enforce destination restrictions across routing and fallback. Ship this
   together with step 1 after the integration tests pass.
3. Add Prometheus counters such as `arouter_security_blocked_total{reason="api_key"}`
   and `arouter_security_redacted_total{reason="api_key"}` (strategy = "redact")
   and a scan duration histogram named `arouter_security_scan_duration_seconds`.
   Use fixed reason labels. Add dashboard counts and administrative settings.
   Keep payloads and matched values out of logs, traces and metrics from day one.
   **Deferred follow-up (web-console work, do not drop):** expose
   `arouter_security_blocked_total` grouped by fixed reason as a dashboard
   count, and expose the `[security]` toggles plus `trusted` engine
   eligibility (loopback + http(s) + no userinfo) as admin settings —
   never echoing secret values. Until then operators have TOML config
   and the Prometheus series.
4. Evaluate custom rules, entropy checks and encoded credential detection using
   synthetic fixtures and a false-positive test set.

## Release checks

- Assert **zero remote requests** using a mock upstream for each blocked case.
  Cover both API formats, streaming modes, profile routes and pool overrides.
- Exercise every rule with synthetic credentials, including nested tool calls,
  earlier messages and a real-looking synthetic token beside a placeholder.
- Verify that clean requests, documentation examples and placeholder-only
  inputs reach the expected provider.
- Test trusted local success, local blocking, local failure with remote
  fallback, mixed pools, untrusted bridges, redirects and retries.
- Simulate scanner failure and exhausted inspection limits. Verify that
  neither case permits remote forwarding.
- Check HTTP status, response envelope and safe location. Verify that no
  synthetic credential appears in errors, logs, traces or metrics.

## Task breakdown

Roughly ordered by dependency. T1–T7 form the vertical slice (T7 is the
resolved trust decision, moved ahead of the policy work); T6 and T8 build
the enforcement layer; T9–T12 close it out.

### Phase 1 — scan core (no proxy changes yet)

| Task | Work | Acceptance |
| --- | --- | --- |
| T1 Config plumbing | `SecurityConfig` in `src/config.rs` + `[security]` block in `config.example.toml`; validation, plan defaults, the `trusted` engine flag from T7, docs | Config parses, defaults apply, invalid values fail closed |
| T2 Pattern catalog | `src/security/patterns.rs`; compiled-once regexes and context rules for the 8 categories; allowlist for placeholders, env refs and ordinary questions | Each rule fires on synthetic credentials; allowlist cases pass; no rule echoes matched text |
| T3 Scanner | `src/security/scanner.rs`; recursive JSON walk returning `{category, location}`; covers system/developer prompts, tool arguments and results, nested serialized JSON; bounded nodes/bytes/time. Locations are built only from recognized schema field names and numeric indices — unrecognized segments render as `<unknown>` — because arbitrary JSON keys can themselves contain credentials. Scan object keys as well as values | Nesting, tool-call JSON-in-JSON, bounds exhaustion returns an incomplete verdict, never clean; location paths never contain raw keys (e.g. `metadata.<actual-secret>` can never be emitted) |
| T4 Policy + wire errors | `src/security/policy.rs`; match → block remote or allow trusted local per `block_local`; incomplete scan → block. Dedicated `secret_detected_error()` helper (the existing `wire_error()` only emits `type` and `message`, not `code`/`param`) so existing error behavior stays unchanged; OpenAI `secret_detected` body with `param` = safe location, Anthropic `type: error` envelope | Unit tests assert the exact serialized output for both protocols; 400 status; no credential leakage in output |
| T5 Module wiring | `pub mod security` in `src/lib.rs`; patterns, scanner and policy exports. T2 uses static detectors, so there is no runtime compilation or fallible initialization; constants are ready before requests | Module compiles and all scanner unit tests pass. Any future fallible rule compilation must complete before startup and fail closed |
| T7 Trusted-local decision | **Resolved** — explicit operator trust via `trusted = true` on `[[local_engines.engines]]` (default false), required together with: loopback destination, direct local inference, no remote bridge, no automatic redirects, and no remote fallback for restricted requests. Unknown destinations are always treated as remote. Config surface lands in T1; enforcement in T8. The `local` pool name alone confers no trust | Decision recorded here; T1 and T8 implement it |

Note: `src/ranking/security.rs` is the unrelated task-route ranking module;
the top-level `src/security/` name is free, and a doc comment should say so.

T7 sits in Phase 1 (moved ahead of the policy work) because its outcome
shapes the T1 config schema and the T4 policy rules.

### Phase 2 — enforcement

| Task | Work | Acceptance |
| --- | --- | --- |
| T6 Entry-point check | Scan in `handle_chat` immediately after `from_slice`, **before** `anthropic_to_openai`: translation rewrites the message structure, so safe locations must come from the pre-conversion body. All route variants already funnel through `handle_chat`, so no per-route work is needed; models/healthz/status/admin/web routes never reach it | Entry-point test: both wires, all route variants |
| T8 Destination enforcement | Carry a restricted-to-trusted-local flag on the request; check the actual upstream in `try_candidates` before every attempt, covering retries, failover and cross-pool fallback. Policy rejection is terminal: never retried, never failed over. **Redirect bypass:** the shared reqwest client (`src/serve/proxy/mod.rs` `client()`) follows redirects by default — a trusted local endpoint could redirect remotely with no routing decision, so disable automatic redirects for restricted requests and re-validate every hop. Enforce policy before dispatching to the Codex, Gemini and OpenAI-compatible adapters. Reuse `config::loopback_host` (reqwest-based, http(s)-only, no userinfo, `localhost` pinned to the loopback rule) as the single trust interpretation; restricted requests must also avoid proxies. Review note (T1 approval): `loopback_host` validates a host only — T8 must match the configured trusted endpoint including scheme, effective port and engine path, pin `localhost` to loopback at connection time (or disallow it for restricted requests), and disable proxies and redirects for restricted requests | Unit test per fallback path with a restricted request; integration test with two mock servers where the trusted one returns 307/308 to the remote one — assert zero requests reach the remote server |

T7 blocks T8. T6 needs T3 and T4. T6 must enforce a scan deadline and
bounded worker permits held until blocking scan workers actually complete,
even when the waiting request times out; timeout returns an incomplete-scan
error (400, `inspection_incomplete`) — never 503 and never a remote forward;
admission saturation alone is 503 `scan_overload`. Before exemptions ship,
dispatch-time policy rejections (403 `restricted_destination`) must also count
in `arouter_security_blocked_total` with a fixed reason so blocked metrics
stay complete. T6 and T8 ship together (plan §Implementation
step 2): blocking at the entry point without destination enforcement leaves the
redirect/fallback hole open, and enforcement without the entry check has no
restricted requests to enforce. T10 is a **mandatory release gate** — no release
with `security.enabled = true` until its checks pass.

### Phase 3 — observability and rollout

| Task | Work | Acceptance |
| --- | --- | --- |
| T9 Metrics | `arouter_security_blocked_total{reason}` counter and `arouter_security_scan_duration_seconds` histogram in `src/serve/metrics.rs`, following the existing hand-rolled registry conventions (`N_`/`H_` consts, `histogram_observe`); audit that no matched values reach logs, traces or metrics | Series expose correctly; leakage audit clean |
| T10 Integration tests | `tests/`, mock upstream as in the existing e2e suites; work through the Release checks list item by item: zero remote requests for blocked cases, both wires, streaming, profile and pool routes, scanner-failure fail-closed, the local trust matrix, envelope checks, leakage grep | Release checks green |
| T11 Rollout evaluation | Synthetic fixtures and a false-positive corpus to evaluate entropy and encoded-credential detection; gates flipping `detect_high_entropy` default | Evaluated with documented results |
| T12 Performance and resilience | The scanner runs on every inference request, including large coding-agent contexts. Benchmark representative 10 KB, 100 KB, 1 MB and 10 MB payloads; verify bounded memory consumption; test deeply nested and malformed serialized JSON; verify concurrent scans do not starve async request handling; confirm exhausted inspection limits fail closed | Documented measured latency overhead per size class; all resilience checks green |
