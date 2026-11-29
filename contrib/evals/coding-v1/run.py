#!/usr/bin/env python3
"""Controlled coding-v1 evaluation runner and arouter ranking bundle builder.

- Routes through the local arouter daemon (`--endpoint`) using exact offering
  model IDs so this script never reads, holds, or logs upstream credentials.
- Enforces an explicit `--max-spend-usd` budget cap before each request.
- Grades extracted Python code in an isolated `python3 -I` subprocess.
- Emits normalized `RankingInput` JSON bundles for `coding-best`,
  `coding-balanced`, and `coding-cheap` with full coverage, provenance,
  operational failure tracking, and one-sided 95% Wilson lower-bound uncertainty.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import math
import re
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

from tasks import EVALUATION_SETUP, RECIPE_VERSION, TASKS, grade_code, suite_sha256

SYSTEM_PROMPT = (
    "You are an expert Python engineer. Implement the requested Python code "
    "accurately and concisely using only the Python standard library. "
    "Keep reasoning brief and direct. "
    "Return ONLY the Python implementation inside a single ```python ... ``` code block, "
    "with no explanations or tests."
)

# One-sided 95% normal quantile (z_0.95) for Wilson score lower bound.
WILSON_Z = 1.6448536269514722


def wilson_lower_bound(passed: int, total: int, z: float = WILSON_Z) -> float:
    """One-sided Wilson score lower bound in [0.0, 1.0]."""
    if total <= 0:
        return 0.0
    p = passed / total
    z2 = z * z
    denom = 1.0 + z2 / total
    center = p + z2 / (2.0 * total)
    margin = z * math.sqrt((p * (1.0 - p) + z2 / (4.0 * total)) / total)
    return max(0.0, (center - margin) / denom)


def extract_python_code(text: str) -> str:
    """Extract Python code from the first fenced code block, else raw text."""
    m = re.search(r"```(?:python|py)?\s*\n(.*?)```", text, re.DOTALL | re.IGNORECASE)
    if m:
        return m.group(1).strip()
    return text.strip()


def legacy_capabilities_to_offering(tokens: list[str]) -> dict[str, str]:
    if not tokens:
        return {
            "vision": "unknown",
            "reasoning": "unknown",
            "tools": "unknown",
            "structured_output": "unknown",
        }
    lower = {t.strip().lower() for t in tokens}
    return {
        "vision": "supported" if "vision" in lower else "unsupported",
        "reasoning": "supported" if "reasoning" in lower else "unsupported",
        "tools": "unknown",
        "structured_output": "unknown",
    }


def variant_obj(cand: dict, evaluation_setup: str) -> dict:
    # Exact Rust `ModelVariant` field order so serde_json::to_string matches bit-for-bit.
    return {
        "canonical_id": cand["canonical_id"],
        "revision": cand.get("revision"),
        "reasoning_effort": cand.get("reasoning_effort"),
        "quantization": cand.get("quantization"),
        "context_tokens": cand.get("context_tokens"),
        "evaluation_setup": evaluation_setup,
    }


def variant_key(v: dict) -> str:
    return json.dumps(v, separators=(",", ":"))


def offering_id(cand: dict) -> str:
    return json.dumps([cand["provider"], cand["account"], cand["upstream_id"]], separators=(",", ":"))


def estimate_max_cost(cands: list[dict], max_tokens: int, est_prompt_tokens: int = 450) -> float:
    total = 0.0
    for c in cands:
        per_task = (
            est_prompt_tokens * c["input_per_mtok"] + max_tokens * c["output_per_mtok"]
        ) / 1_000_000.0
        total += per_task * len(TASKS)
    return total


def call_model(
    endpoint: str,
    model_id: str,
    prompt: str,
    max_tokens: int,
    timeout_secs: float,
    caller_name: str,
) -> tuple[str | None, int, int, float, str | None, str | None]:
    payload = {
        "model": model_id,
        "temperature": 0.0,
        "max_tokens": max_tokens,
        "stream": True,
        "stream_options": {"include_usage": True},
        "messages": [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": prompt},
        ],
    }
    req = urllib.request.Request(
        endpoint,
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "X-Arouter-User": caller_name,
        },
        method="POST",
    )
    t0 = time.monotonic()
    content_parts: list[str] = []
    reasoning_parts: list[str] = []
    finish_reason: str | None = None
    tin = 0
    tout = 0
    try:
        with urllib.request.urlopen(req, timeout=timeout_secs) as resp:
            for raw_line in resp:
                line = raw_line.decode("utf-8", errors="replace").strip()
                if not line.startswith("data:"):
                    continue
                data = line[5:].strip()
                if not data or data == "[DONE]":
                    continue
                try:
                    chunk = json.loads(data)
                except json.JSONDecodeError:
                    continue
                usage = chunk.get("usage")
                if isinstance(usage, dict):
                    if usage.get("prompt_tokens") is not None:
                        tin = int(usage["prompt_tokens"])
                    if usage.get("completion_tokens") is not None:
                        tout = int(usage["completion_tokens"])
                choices = chunk.get("choices") or []
                if choices:
                    c0 = choices[0]
                    if c0.get("finish_reason"):
                        finish_reason = str(c0["finish_reason"])
                    delta = c0.get("delta") or {}
                    dc = delta.get("content")
                    if isinstance(dc, str) and dc:
                        content_parts.append(dc)
                    dr = delta.get("reasoning_content") or delta.get("reasoning")
                    if isinstance(dr, str) and dr:
                        reasoning_parts.append(dr)
    except urllib.error.HTTPError as e:
        dt_ms = (time.monotonic() - t0) * 1000.0
        return None, tin, tout, dt_ms, finish_reason, f"http_{e.code}"
    except Exception as e:
        dt_ms = (time.monotonic() - t0) * 1000.0
        return None, tin, tout, dt_ms, finish_reason, f"transport_{type(e).__name__}"
    dt_ms = (time.monotonic() - t0) * 1000.0
    content = "".join(content_parts)
    reasoning = "".join(reasoning_parts)
    # Conservative fallback if an upstream omits usage fields: estimate tokens
    # as UTF-8 bytes / 4 (including reasoning tokens) so the runner's spend cap
    # never treats uncounted responses as free.
    if tin == 0:
        tin = max(1, (len(SYSTEM_PROMPT.encode("utf-8")) + len(prompt.encode("utf-8"))) // 4)
    if tout == 0 and (content or reasoning):
        tout = max(1, (len(content.encode("utf-8")) + len(reasoning.encode("utf-8"))) // 4)
    if not content.strip():
        tag = f"empty_content:{finish_reason}" if finish_reason else "empty_content"
        return None, tin, tout, dt_ms, finish_reason, tag
    return content, tin, tout, dt_ms, finish_reason, None


def build_bundles(
    spec: dict,
    candidate_records: list[dict],
    now_unix: int,
    out_dir: Path,
) -> list[Path]:
    defaults = spec["selection_defaults"]
    written = []
    for policy in ("best", "balanced", "cheap"):
        bundle = {
            "schema_version": 1,
            "rules": {
                "use_case": "coding",
                "policy": policy,
                "pool": "ondemand",
                "source": "arouter-coding-eval",
                "recipe_version": RECIPE_VERSION,
                "workload_version": spec["workload"]["profile_version"],
                "now": now_unix,
                "max_evidence_age_secs": defaults["max_evidence_age_secs"],
                "max_price_age_secs": defaults["max_price_age_secs"],
                "min_samples": defaults["min_samples"],
                "quality_floor": defaults["quality_floor"],
                "quality_gap": defaults["quality_gap"],
                "max_task_usd": defaults["max_task_usd"],
            },
            "candidates": candidate_records,
        }
        path = out_dir / f"coding-{policy}.bundle.json"
        path.write_text(json.dumps(bundle, indent=2) + "\n", encoding="utf-8")
        written.append(path)
    return written


def main() -> int:
    ap = argparse.ArgumentParser(description="Run controlled coding-v1 evaluation and build arouter ranking bundles.")
    ap.add_argument("--candidates", type=Path, default=Path(__file__).with_name("candidates.json"))
    ap.add_argument("--endpoint", default="http://127.0.0.1:3929/ondemand/v1/chat/completions")
    ap.add_argument("--out-dir", type=Path, required=True, help="Directory for results.json and *.bundle.json")
    ap.add_argument("--max-spend-usd", type=float, default=3.50, help="Hard spend cap across the entire run")
    ap.add_argument("--max-tokens", type=int, default=24576)
    ap.add_argument("--timeout-secs", type=float, default=300.0)
    ap.add_argument("--concurrency", type=int, default=4, help="Max concurrent requests per model")
    ap.add_argument("--caller", default="eval-coding-v1")
    ap.add_argument("--dry-run", action="store_true", help="Print cost estimate and validate suite without calling providers")
    args = ap.parse_args()

    spec = json.loads(args.candidates.read_text(encoding="utf-8"))
    cands = spec["candidates"]
    setup = spec.get("evaluation_setup", EVALUATION_SETUP)
    sha = suite_sha256()
    worst_usd = estimate_max_cost(cands, args.max_tokens)

    print(f"Suite: {RECIPE_VERSION} ({len(TASKS)} tasks, sha256={sha[:12]})")
    print(f"Setup: {setup} | Endpoint: {args.endpoint}")
    print(f"Candidates ({len(cands)}): {', '.join(c['model_id'] for c in cands)}")
    print(f"Estimated worst-case spend (assuming full {args.max_tokens} out tokens/task): ${worst_usd:.3f}")
    print(f"Configured hard spend cap: ${args.max_spend_usd:.2f}")

    if args.dry_run:
        print("Dry-run complete — no providers contacted.")
        return 0

    args.out_dir.mkdir(parents=True, exist_ok=True)
    run_ts = int(time.time())
    artifact_ref = f"eval-{RECIPE_VERSION}-{run_ts}"
    source_rev = f"{RECIPE_VERSION}-{sha[:12]}"

    spend_lock = threading.Lock()
    total_spent = 0.0
    total_held = 0.0
    aborted = False
    summary_models = []
    bundle_candidates = []

    for cand in cands:
        mid = cand["model_id"]
        print(f"\n=== Evaluating {mid} ===", flush=True)
        est_per_task = (500 * cand["input_per_mtok"] + args.max_tokens * cand["output_per_mtok"]) / 1_000_000.0
        outcomes_by_idx: dict[int, dict] = {}

        def run_one(idx: int, task: dict) -> tuple[int, dict | None]:
            nonlocal total_spent, total_held, aborted
            with spend_lock:
                if aborted or total_spent + total_held + est_per_task > args.max_spend_usd:
                    aborted = True
                    return idx, None
                total_held += est_per_task

            try:
                content, tin, tout, dt_ms, finish_reason, err = call_model(
                    args.endpoint, mid, task["prompt"], args.max_tokens, args.timeout_secs, args.caller
                )
                cost = (tin * cand["input_per_mtok"] + tout * cand["output_per_mtok"]) / 1_000_000.0
            finally:
                with spend_lock:
                    total_held = max(0.0, total_held - est_per_task)

            if err is not None:
                ok, reason = False, err
            else:
                code = extract_python_code(content)
                ok, reason = grade_code(code, task["tests"])
                if not ok and finish_reason and finish_reason != "stop":
                    reason = f"{reason}({finish_reason})"

            with spend_lock:
                total_spent += cost
                cum = total_spent
            mark = "PASS" if ok else f"FAIL({reason})"
            print(f"  {task['id']:32} {mark:30} {dt_ms:6.0f}ms  ${cost:.5f} (cum ${cum:.4f})", flush=True)
            return idx, {
                "task_id": task["id"],
                "passed": ok,
                "reason": reason,
                "finish_reason": finish_reason,
                "op_error": err is not None,
                "tokens_in": tin,
                "tokens_out": tout,
                "latency_ms": round(dt_ms, 1),
                "cost_usd": round(cost, 6),
            }

        workers = max(1, args.concurrency)
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [pool.submit(run_one, i, task) for i, task in enumerate(TASKS)]
            for fut in as_completed(futs):
                idx, outcome = fut.result()
                if outcome is not None:
                    outcomes_by_idx[idx] = outcome

        task_outcomes = [outcomes_by_idx[i] for i in sorted(outcomes_by_idx)]
        passed = sum(1 for o in task_outcomes if o["passed"])
        op_failures = sum(1 for o in task_outcomes if o["op_error"])
        latencies = [o["latency_ms"] for o in task_outcomes if not o["op_error"]]
        model_in = sum(o["tokens_in"] for o in task_outcomes)
        model_out = sum(o["tokens_out"] for o in task_outcomes)
        model_cost = sum(o["cost_usd"] for o in task_outcomes)
        for o in task_outcomes:
            o.pop("op_error", None)
        if aborted:
            print(
                f"  STOP: spend cap ${args.max_spend_usd:.2f} reached (spent ${total_spent:.4f})",
                file=sys.stderr,
            )

        evaluated = len(task_outcomes)
        n_req = len(TASKS)
        rate = (passed / evaluated) if evaluated else 0.0
        score_val = round(100.0 * rate, 4)
        lower = wilson_lower_bound(passed, evaluated)
        uncertainty = round(max(0.0, score_val - 100.0 * lower), 4)
        avg_lat = round(sum(latencies) / len(latencies), 1) if latencies else None

        v = variant_obj(cand, setup)
        oid = offering_id(cand)
        vkey = variant_key(v)

        offering = {
            "variant": v,
            "provider": cand["provider"],
            "account": cand["account"],
            "upstream_id": cand["upstream_id"],
            "wire": cand["wire"],
            "pricing": {
                "currency": "USD",
                "uncached_input_per_mtok": cand["input_per_mtok"],
                "cached_input_per_mtok": None,
                "output_per_mtok": cand["output_per_mtok"],
                "other_billable": [],
                "observed_at_unix": run_ts,
            },
            "capabilities": legacy_capabilities_to_offering(cand.get("legacy_capabilities", [])),
            "pools": cand["pools"],
            "profiles": cand.get("profiles", []),
        }
        raw_results = [
            {"metric": "tasks_passed", "value": float(passed), "unit": "tasks"},
            {"metric": "tasks_evaluated", "value": float(evaluated), "unit": "tasks"},
            {"metric": "operational_failures", "value": float(op_failures), "unit": "count"},
            {"metric": "eval_spend", "value": round(model_cost, 6), "unit": "USD"},
        ]
        if avg_lat is not None:
            raw_results.append({"metric": "mean_latency", "value": avg_lat, "unit": "ms"})

        evidence = {
            "subject": {
                "Offering": {
                    "offering_id": oid,
                    "variant_key": vkey,
                }
            },
            "use_case": "coding",
            "source": "arouter-coding-eval",
            "source_kind": "local-evaluation",
            "recipe_version": RECIPE_VERSION,
            "measurements": {
                "quality": {"value": score_val, "uncertainty": uncertainty},
                "samples": evaluated,
                "unnecessary_refusal_rate": None,
                "useful_completion_rate": None,
                "operational_failures": op_failures,
                "latency_ms": avg_lat,
            },
            "coverage": {"evaluated": evaluated, "required": n_req},
            "provenance": {
                "source_revision": source_rev,
                "artifact_ref": artifact_ref,
                "raw_results": raw_results,
            },
            "observed_at_unix": run_ts,
            "confidence": "high" if evaluated == n_req and op_failures == 0 else "medium",
        }

        bundle_candidates.append({
            "offering": offering,
            "evidence": evidence,
            "usage": spec["workload"],
        })
        summary_models.append({
            "model_id": mid,
            "passed": passed,
            "evaluated": evaluated,
            "required": n_req,
            "quality_value": score_val,
            "uncertainty": uncertainty,
            "conservative_quality": round(max(0.0, score_val - uncertainty), 4),
            "operational_failures": op_failures,
            "mean_latency_ms": avg_lat,
            "tokens_in": model_in,
            "tokens_out": model_out,
            "eval_cost_usd": round(model_cost, 6),
            "tasks": task_outcomes,
        })
        if aborted:
            break

    now_unix = int(time.time())
    bundles = build_bundles(spec, bundle_candidates, now_unix, args.out_dir)
    results_path = args.out_dir / "results.json"
    results_path.write_text(
        json.dumps(
            {
                "recipe_version": RECIPE_VERSION,
                "source_revision": source_rev,
                "artifact_ref": artifact_ref,
                "evaluated_at_unix": run_ts,
                "total_eval_cost_usd": round(total_spent, 6),
                "models": summary_models,
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    print(f"\nDone. Total eval spend: ${total_spent:.4f}")
    print(f"Results: {results_path}")
    for b in bundles:
        print(f"Bundle:  {b}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
