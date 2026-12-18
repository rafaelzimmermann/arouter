# Secret detection — evaluation results (T11)

**Status** — Evaluated (Gitleaks v8.30-aligned catalog). Corpus:
`tests/fixtures/secret-detection-corpus.json` (36 positives, 39 negatives,
5 known-gap cases), pinned by `tests/security_detection_eval.rs` alongside a
live coding-agent dogfood check over `arouter`'s own source and docs.

## Method

Each corpus positive carries its expected category (the metric reason
label) and is asserted exactly — not merely "detected" — at both the text
level (`security::patterns::detect`) and through `security::scanner::scan`
as it would appear in a real payload (field context preserved, positives
prefixed with prose to prove context-independence). The corpus is
synthetic; it exercises rule shapes, not real-world leak distributions.

## Results (default config)

| Metric | Result |
| --- | --- |
| Recall on labeled positives | **36/36 (100%)**, each with the expected category |
| False positives on labeled negatives | **0/39** |
| Coding-agent repo dogfood (`src/` + `docs/` + `config.example.toml`) | **0 false positives** |
| Scanner vs text-level agreement | identical (no walk-induced FPs, no lost or reclassified positives) |

Positive coverage by category: OpenAI (legacy/project), Anthropic, Gemini,
OpenRouter keys (`api_key`); AWS access-key IDs, AWS secret assignments, and
Azure AD client secrets (`cloud_credential`); GitHub
(classic/OAuth/fine-grained), GitLab, Slack bot/app/app-level tokens and
incoming webhooks (`token`); full PEM/OpenSSH private-key blocks (>= 64
base64 payload chars with entropy >= 3.0) in every form the catalog
matches — RSA, EC, DSA, generic, OpenSSH, encrypted (`private_key`);
password fields (string and numeric), env/inline/quoted assignments
(`password`); Postgres/MySQL/MongoDB/Redis URIs (`connection_string`);
Bearer JWT, Basic auth, compact `Authorization:Bearer` headers, and
`curl -u user:pass` (`authorization`); and credentials in prose or inside
serialized tool arguments.

Negative coverage (clean): UUIDs, SHA-256/MD5 hex, base64 image/data
blobs, prose (including sentences with `basic` and `bearer`), Rust/TS source
code (`pub fn validate_password(password: &str)`, `interface Login`), bare
PEM header string literals (`-----BEGIN PRIVATE KEY-----`), truncated
documentation PEM stubs (`MIIE...`), `apikey` keywords and placeholders
(`Authorization: Bearer apikey`, `Authorization: Bearer YOUR_API_KEY`,
`"apiKey": "apikey"`, `"apiKey": "local"`, `"password": "apikey"`,
`"password": "string"`), boolean flags (`"require_password": "false"`),
AWS `*EXAMPLE` doc keys (`AKIAIOSFODNN7EXAMPLE`), repeated-char dummy tokens
(`ghp_xxxx…`), env refs (`Bearer ${API_TOKEN}`, `DB_PASSWORD=${DB_PASS}`,
`DB_PASSWORD=$DB_PASS`), `<REDACTED>` placeholders, questions about
passwords, versions, URLs without credentials, IP:port, dates, long
identifiers, a bare JWT without an authorization scheme,
`auth = "env:OPENROUTER_API_KEY"` config style, lookalike words
(`risk-management`, `flask-based`), and a hex nonce under a
`client_secret`-named field.

## Entropy (`detect_high_entropy`)

Measured with the toggle on: **0/39 false positives** on the negative
corpus. Three mechanisms hold the line: the Gitleaks-aligned field gate
(only values under `secret`/`token`/`apikey`-named fields are eligible,
excluding LLM/pagination metadata like `max_tokens` and `next_page_token`),
the identifier/stopword allowlist (`^[A-Za-z_.-]+$` and sequential alphabet
tables), and the hex alphabet cap at 4 bits — below the 4.5 threshold — so
even a 64-char hex nonce under `client_secret` stays clean. The toggle
additionally catches unlabelled high-entropy values under secret-named
fields (e.g. a random 35-char `client_secret` or `apiKey`), which the format
rules miss.

**Decision: default stays `false`.** The corpus is synthetic and small;
the context gate has not been evaluated against real coding-agent
traffic, where secret-named fields can legitimately hold generated
non-credential identifiers (session ids, nonce fields in base64 — whose
64-symbol alphabet is *not* entropy-capped). The measured zero-FP result
makes it a low-risk operator opt-in, not a default.

## Known gaps

5 pinned corpus cases across 3 categories, plus one structural limit:

1. **Encoded credentials** — base64- and hex-encoded provider keys and
   passwords are not decoded before scanning; both pass. Decoding every
   plausible encoding multiplies scan cost and false positives; deferred
   until real traffic shows encoded leaks matter.
2. **Unlabelled or obfuscated secrets** — a random password with no
   key-name context and no known prefix passes, as does a key split
   across lines or reversed (indistinguishable from ordinary strings by
   design).
3. **Binary attachments** — not scanned as text; not representable in a
   text corpus, so pinned only as a documented limit, not a fixture.

If a future rule starts catching a pinned gap, move the case to
`positives` (with its category) and update this document.

## Performance (T12)

Measured on the benchmark payloads in `tests/security_perf.rs` (repeated
ordinary chat messages, clean content; debug / release build):

| Size | Serialized bytes | Debug | Release |
| --- | --- | --- | --- |
| 10 KB | 9,709 | ~11 ms | ~0.34 ms |
| 100 KB | 98,327 | ~41 ms | ~3.5 ms |
| 1 MB | 1,007,900 | ~0.51 s | ~24 ms |
| 10 MB | 10,078,766 | ~5.1 s | ~247 ms |

Scanning is ~linear in payload size (~25 µs/KB release). Worker admission
and dispatch add sub-millisecond overhead on top.

**Default budgets:** the raised defaults cover 10 MB many-node payloads:
64 MiB bytes, 1,000,000 nodes, depth 128, and 1 MiB embedded-JSON
candidates. (Originally 16 MiB / 100k nodes / depth 64 / 64 KiB; the
100k-node budget only covered ~5–6 MB of typical chat messages, so large
coding-agent contexts tripped `inspection_incomplete` even though a scan
costs only ~25 µs/KB. A 10 MB scan is ~247 ms release, well inside the
2 s worker deadline.) Every limit is configurable under `[security]`
(`max_scan_bytes`, `max_scan_nodes`, `max_scan_depth`,
`max_embedded_json_bytes`; zero fails validation at load) so operators
can tighten or loosen without a rebuild. Crossing any budget still fails
closed as `inspection_incomplete` (400), never silently passes; the
rejection log names the exact cause (`scan_bytes_limit`,
`scan_nodes_limit`, `scan_depth_limit`, `embedded_json_bytes_limit`,
`malformed_embedded_json`, `scan_deadline`).

The 2 s worker deadline bounds the caller's wait and response
time — the underlying blocking scan may continue in its worker until it
completes or exhausts the scan budgets (the permit is held until then),
which is what keeps the process-wide worker bound honest.

Resilience checks (all green, `tests/security_perf.rs`):

- 10k-deep nesting trips the depth budget (128) and returns `Incomplete`
  immediately — no unbounded recursion. (The fixture runs on a dedicated
  large-stack thread because serde_json's own recursive *Drop* needs the
  stack; the scanner's recursion is bounded regardless.)
- Malformed expected-arguments JSON and oversized bracket-leading candidates
  fail closed (default 1 MiB embedded cap; configurable).
- 16 concurrent 2 MB scans with 4 worker permits (a cheap saturation
  fixture — the 10 MB variant is covered by the size-class benchmark):
  the 12 waiting requests return `ScanFailure::Overloaded` after the
  100 ms admission bound (the HTTP layer maps this to 503 `scan_overload`)
  instead of queueing, and an async ticker demonstrably advances *while*
  the blocking scans are in flight — a `timeout`-guarded watch on the tick
  counter would fire if the runtime were starved. Blocking scans never
  starve the async runtime (workers are `spawn_blocking`; permits are
  owned inside the closure).

## Operator guidance

- The default rule set is high-precision: on this corpus it blocks every
  labeled credential with the expected category and zero false positives
  on clean content.
- Turn `detect_high_entropy = true` if unlabelled secrets under
  secret-named fields are a concern in your traffic; measured FP cost on
  clean corpus content is zero.
- The embedded-JSON candidate cap and the byte/node/depth budgets
  (configurable under `[security]`) bound worst-case scan work;
  oversized inputs fail closed with
  `inspection_incomplete` (400), never silently pass, and the rejection
  log names the cause.
