#!/usr/bin/env bash
# Bounded weekly coding-v1 evaluation + fail-closed ranking publication.
#
# 1. Self-tests the 24-task coding-v1 benchmark.
# 2. Runs a spend-capped evaluation through the local arouter daemon (no
#    upstream credentials read or stored by this script).
# 3. Stages candidate bundles into a temporary directory inside the arouter
#    container and validates them with `arouter rank shadow` against the live
#    config. Aborts without touching live rankings if any route loses all
#    eligible candidates or coverage is incomplete.
# 4. Atomically moves validated bundles into place, publishes them via
#    `arouter rank apply` (guarded by ranking.lock + bounded history), and
#    signals SIGHUP so the daemon activates them without restarting.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
COMPOSE_DIR="${AROUTER_COMPOSE_DIR:-/home/spike/srv/arouter}"
SERVICE="${AROUTER_SERVICE:-arouter}"
CONTAINER_CONFIG="${AROUTER_CONTAINER_CONFIG:-/etc/arouter/arouter.toml}"
CONTAINER_BUNDLE_DIR="${AROUTER_CONTAINER_BUNDLE_DIR:-/var/lib/arouter/bundles/coding-v1}"
ENDPOINT="${AROUTER_EVAL_ENDPOINT:-http://127.0.0.1:3929/ondemand/v1/chat/completions}"
MAX_SPEND_USD="${AROUTER_EVAL_MAX_SPEND_USD:-2.50}"
MAX_TOKENS="${AROUTER_EVAL_MAX_TOKENS:-24576}"
TIMEOUT_SECS="${AROUTER_EVAL_TIMEOUT_SECS:-300}"
CONCURRENCY="${AROUTER_EVAL_CONCURRENCY:-4}"
CALLER="${AROUTER_EVAL_CALLER:-rank-refresh-weekly}"
DOCKER_BIN="${DOCKER_BIN:-$(command -v docker)}"

DRY_RUN=0
PUBLISH_ONLY_FROM=""

usage() {
  cat <<'EOF'
Usage: refresh-production.sh [options]

Options:
  --dry-run                  Self-test suite, print cost estimate, and shadow-check
                             currently staged production bundles without spending.
  --publish-only-from DIR    Skip evaluation and validate/publish bundles from DIR.
  --max-spend-usd AMOUNT     Hard spend cap in USD (default: 2.50).
  --max-tokens N             Max tokens per task (default: 24576).
  --timeout-secs N           Per-request timeout in seconds (default: 300).
  --concurrency N            Max concurrent eval requests (default: 4).
  -h, --help                 Show this help.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=1; shift ;;
    --publish-only-from) PUBLISH_ONLY_FROM="$2"; shift 2 ;;
    --max-spend-usd) MAX_SPEND_USD="$2"; shift 2 ;;
    --max-tokens) MAX_TOKENS="$2"; shift 2 ;;
    --timeout-secs) TIMEOUT_SECS="$2"; shift 2 ;;
    --concurrency) CONCURRENCY="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

compose() {
  "$DOCKER_BIN" compose --project-directory "$COMPOSE_DIR" "$@"
}

echo "[1/5] Verifying coding-v1 suite self-test..."
python3 "$SCRIPT_DIR/tasks.py" --self-test >/dev/null

if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "[2/5] Dry-run cost estimate (no providers contacted)..."
  python3 "$SCRIPT_DIR/run.py" \
    --out-dir /tmp/arouter-coding-v1-dry-run \
    --endpoint "$ENDPOINT" \
    --max-spend-usd "$MAX_SPEND_USD" \
    --max-tokens "$MAX_TOKENS" \
    --timeout-secs "$TIMEOUT_SECS" \
    --concurrency "$CONCURRENCY" \
    --caller "$CALLER" \
    --dry-run
  echo "[3/5] Shadow-checking currently staged container bundles..."
  compose exec -T "$SERVICE" arouter rank shadow \
    --config "$CONTAINER_CONFIG" \
    "$CONTAINER_BUNDLE_DIR/coding-best.bundle.json" \
    "$CONTAINER_BUNDLE_DIR/coding-balanced.bundle.json" \
    "$CONTAINER_BUNDLE_DIR/coding-cheap.bundle.json"
  echo "Dry-run complete."
  exit 0
fi

TMP_HOST_DIR=""
STAGING_CONTAINER_DIR=""
cleanup() {
  if [[ -n "$TMP_HOST_DIR" && -d "$TMP_HOST_DIR" ]]; then
    rm -rf "$TMP_HOST_DIR"
  fi
  if [[ -n "$STAGING_CONTAINER_DIR" ]]; then
    compose exec -T "$SERVICE" rm -rf "$STAGING_CONTAINER_DIR" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

if [[ -n "$PUBLISH_ONLY_FROM" ]]; then
  BUNDLE_SRC="$PUBLISH_ONLY_FROM"
  echo "[2/5] Skipping evaluation; using existing bundles from $BUNDLE_SRC"
else
  TMP_HOST_DIR="$(mktemp -d -t arouter-coding-v1-XXXXXX)"
  BUNDLE_SRC="$TMP_HOST_DIR"
  echo "[2/5] Running bounded coding-v1 evaluation (cap=\$${MAX_SPEND_USD}, max_tokens=${MAX_TOKENS})..."
  python3 "$SCRIPT_DIR/run.py" \
    --out-dir "$BUNDLE_SRC" \
    --endpoint "$ENDPOINT" \
    --max-spend-usd "$MAX_SPEND_USD" \
    --max-tokens "$MAX_TOKENS" \
    --timeout-secs "$TIMEOUT_SECS" \
    --concurrency "$CONCURRENCY" \
    --caller "$CALLER"
fi

for f in coding-best.bundle.json coding-balanced.bundle.json coding-cheap.bundle.json; do
  if [[ ! -s "$BUNDLE_SRC/$f" ]]; then
    echo "ERROR: missing expected bundle $BUNDLE_SRC/$f — aborting without touching live rankings" >&2
    exit 1
  fi
done

STAGING_CONTAINER_DIR="${CONTAINER_BUNDLE_DIR%/*}/.coding-v1-staging.$$"
echo "[3/5] Staging bundles inside container ($STAGING_CONTAINER_DIR) and running shadow gate..."
compose exec -T "$SERVICE" mkdir -p "$STAGING_CONTAINER_DIR"
for f in coding-best.bundle.json coding-balanced.bundle.json coding-cheap.bundle.json; do
  compose exec -T "$SERVICE" sh -c "cat > '$STAGING_CONTAINER_DIR/$f'" < "$BUNDLE_SRC/$f"
done

SHADOW_JSON="$(
  compose exec -T "$SERVICE" arouter rank shadow \
    --config "$CONTAINER_CONFIG" \
    "$STAGING_CONTAINER_DIR/coding-best.bundle.json" \
    "$STAGING_CONTAINER_DIR/coding-balanced.bundle.json" \
    "$STAGING_CONTAINER_DIR/coding-cheap.bundle.json"
)"

python3 - "$SHADOW_JSON" <<'PY'
import json, sys

report = json.loads(sys.argv[1])
cov = report.get("coverage", {})
total = cov.get("offerings_total", 0)
with_ev = cov.get("offerings_with_evidence", 0)
if total <= 0 or with_ev < total:
    print(f"FAIL: incomplete offering coverage ({with_ev}/{total})", file=sys.stderr)
    sys.exit(1)

expected = {"arouter-coding-best", "arouter-coding-balanced", "arouter-coding-cheap"}
by_route = {r["route"]: r for r in report.get("routes", [])}
missing = sorted(expected - set(by_route))
if missing:
    print(f"FAIL: missing routes in shadow report: {missing}", file=sys.stderr)
    sys.exit(1)

for route in sorted(expected):
    cands = by_route[route].get("task_candidates", [])
    if not cands:
        print(f"FAIL: route {route} has 0 eligible candidates — refusing to overwrite live rankings", file=sys.stderr)
        sys.exit(1)
    print(f"  OK {route}: candidates={cands} (pick_usd={by_route[route].get('task_pick_usd')})")
PY

echo "[4/5] Promoting validated bundles and publishing via arouter rank apply..."
compose exec -T "$SERVICE" sh -c "
  set -e
  mkdir -p '$CONTAINER_BUNDLE_DIR'
  for f in coding-best.bundle.json coding-balanced.bundle.json coding-cheap.bundle.json; do
    mv '$STAGING_CONTAINER_DIR/'\"\$f\" '$CONTAINER_BUNDLE_DIR/'\"\$f\"
  done
"
compose exec -T "$SERVICE" arouter rank apply \
  --config "$CONTAINER_CONFIG" \
  "$CONTAINER_BUNDLE_DIR/coding-best.bundle.json" \
  "$CONTAINER_BUNDLE_DIR/coding-balanced.bundle.json" \
  "$CONTAINER_BUNDLE_DIR/coding-cheap.bundle.json"

echo "[5/5] Signaling SIGHUP to activate refreshed rankings..."
compose kill -s HUP "$SERVICE"
echo "Weekly coding-v1 refresh complete."
