# Controlled coding evaluation (`coding-v1`)

Self-contained, deterministic Python coding benchmark used to produce honest,
reproducible `local-evaluation` ranking inputs for `arouter-coding-best`,
`arouter-coding-balanced`, and `arouter-coding-cheap`.

## Methodology

- **Task suite (`tasks.py`):** 24 equally weighted coding tasks across
  `algorithms`, `parsing`, `systems`, and `debugging` (interval arithmetic,
  lexicographic topological sort, linear-time glob matching, recursive-descent
  expression parsing, chunked UTF-8 SSE framing, TTL-LRU cache, atomic RFC 6902
  JSON Patch, Vixie cron matching, token bucket, Cargo SemVer resolver,
  CommonMark fenced-block heading extractor, UTF-8 byte truncation, RFC 4180
  CSV parser, circuit breaker, path-traversal guard, minimal line diff,
  RFC 9110 `Retry-After` parser, rolling-window budget tracker, mini-TOML
  parser, deterministic policy ranker, boolean query DSL, latency-constrained
  shortest path, sliding quantile, and nested template renderer).
- **Self-test:** `python3 tasks.py --self-test` verifies all 24 reference
  solutions pass 100% of hidden unit tests.
- **Inference settings (`coding-v1-temp0-max24576-py3`):** `temperature = 0.0`,
  `max_tokens = 24576`, SSE streaming (`stream = true`, `include_usage = true`),
  routed through `arouter` (`/ondemand/v1/chat/completions`) by exact model ID
  so the runner never reads or stores upstream credentials.
- **Grading:** Extracted Python code runs in an isolated `python3 -I` subprocess
  with a 5-second timeout. Each task scores `1.0` iff all hidden unit tests
  pass, else `0.0`. Transport/HTTP/empty errors are counted separately in
  `operational_failures` and receive `0.0` task credit.
- **Quality & uncertainty:**
  - `quality.value = 100 * passed / evaluated`
  - `quality.uncertainty = quality.value - 100 * wilson_lower(passed, evaluated, z=1.64485)`
    (one-sided 95% Wilson score lower bound), so `conservative_quality` equals
    the exact 95% Wilson lower bound.
- **Workload cost basis (`coding-task-v1`):** `8,000` uncached input tokens +
  `1,500` output tokens per representative coding turn, priced from explicit
  candidate rates in `candidates.json`.
- **Spend cap:** `--max-spend-usd` aborts before issuing any request whose
  worst-case token cost would exceed the configured limit.

## Usage

```sh
# 1. Verify all 24 reference solutions pass
python3 contrib/evals/coding-v1/tasks.py --self-test

# 2. Dry-run cost estimate (contacts no providers)
python3 contrib/evals/coding-v1/run.py --out-dir /tmp/coding-v1 --dry-run

# 3. Run controlled evaluation against local arouter (with explicit spend cap)
python3 contrib/evals/coding-v1/run.py --out-dir /tmp/coding-v1 --max-spend-usd 2.50

# 4. Inspect selections and shadow report before activation
arouter rank explain /tmp/coding-v1/coding-best.bundle.json
arouter rank explain /tmp/coding-v1/coding-balanced.bundle.json
arouter rank explain /tmp/coding-v1/coding-cheap.bundle.json

# 5. Automated bounded weekly refresh + fail-closed shadow gate + rank apply + SIGHUP
contrib/evals/coding-v1/refresh-production.sh --dry-run
contrib/evals/coding-v1/refresh-production.sh --max-spend-usd 2.50
```

## Binding to arouter config

`mapping.example.toml` is the config fragment that binds these bundles to
`[[ranking.models]]` identities. Activation resolves every candidate through
those mappings and rejects the whole snapshot on any mismatch, so the two
files must agree field-for-field.

`cargo test --test coding_eval_binding` proves it offline (no provider
contact, no spend):

- `example_mapping_reproduces_harness_identities` — replays this runner's
  `offering_id()`/`variant_key()` derivation and requires the config-derived
  offering and variant key, prices, capabilities, and pools to match
  `candidates.json` exactly. Variant-key field order is load-bearing:
  `ModelVariant::key()` serializes in declaration order, so a reordered key
  never matches evidence.
- `harness_shaped_bundles_activate_against_example_mapping` — builds bundles
  in the runner's record shape, scores them, and requires
  `RouteTable::build` to activate all three policies with the expected
  ordering (`best` → higher quality, `cheap` → lower price).

Run it after editing `candidates.json` or the mapping fragment.
