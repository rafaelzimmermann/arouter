#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Deploy arouter to the production Docker Compose service.

Usage:
  AROUTER_DOCKER_CONTEXT=prod \
  AROUTER_PROD_COMPOSE_FILE=/srv/arouter/compose.yaml \
  AROUTER_PROD_SERVICE=arouter \
  ./scripts/production.sh deploy production

Use ./scripts/production.sh provision production with the same required environment to
reconcile the installed image, restart policy, and health without building.

Use ./scripts/production.sh bluegreen production for a zero-downtime release when
nginx fronts the service. It starts a green container with the new image on the
same network/volumes, switches nginx to it (reload = no dropped requests),
recreates the Compose service, switches nginx back, and removes green. A
background prober hits the public vhost for the whole window and the script
fails if a single request is dropped. Required extra environment:

  AROUTER_NGINX_CONF_FILE     nginx conf file containing the upstream
                              (must contain exactly one `http://<service>:`
                              reference and a `resolver` directive — the
                              variable-upstream + Docker DNS pattern)
  AROUTER_NGINX_CONTAINER     nginx container name (used for `nginx -t`/reload)
  AROUTER_VHOST               public vhost Host header used for probing

Optional environment:
  AROUTER_NGINX_PORT          host port nginx listens on (default 80)
  AROUTER_DEPLOY_SHA          Commit to deploy; defaults to origin/main
  AROUTER_IMAGE               Image tag; defaults to arouter:<full commit SHA>
  AROUTER_PROD_ENV            Defaults file sourced before reading the
                              environment (default: .production.env at the
                              repo root, gitignored — see
                              .production.env.example)

The production Compose service must set `image: ${AROUTER_IMAGE}`. All deploy
actions build that image from a clean Git archive of the selected commit,
verify the Compose service resolves to the same image, recreate that service,
and check its /healthz endpoint. All actions enforce restart: always via a
Compose override. The Docker daemon must be enabled at boot on the production
host. A bluegreen run with the currently running SHA is a harmless rehearsal:
nothing is recreated, but the full cutover path is exercised.
EOF
}

die() {
  printf 'production.sh: %s\n' "$*" >&2
  exit 1
}

if [[ ( "${1:-}" != "deploy" && "${1:-}" != "provision" && "${1:-}" != "bluegreen" ) \
      || "${2:-}" != "production" || $# -ne 2 ]]; then
  usage >&2
  exit 2
fi

action="$1"
root_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

# Optional defaults file so a release is one command (never commit real values;
# .production.env is gitignored, .production.env.example documents the keys).
prod_env="${AROUTER_PROD_ENV:-$root_dir/.production.env}"
if [[ -f "$prod_env" ]]; then
  # The file should use `: "${VAR:=value}"` defaults so the environment
  # always wins; enforce that regardless by restoring the caller's AROUTER_*
  # values over any plain assignments the file made.
  declare -A __env_before=()
  while IFS='=' read -r __k; do
    [[ "$__k" == AROUTER_* ]] && __env_before["$__k"]="${!__k}"
  done < <(compgen -v | grep '^AROUTER_' || true)
  # shellcheck disable=SC1090
  source "$prod_env"
  for __k in "${!__env_before[@]}"; do
    export "$__k=${__env_before[$__k]}"
  done
  unset __env_before __k 2>/dev/null || true
fi

docker_context="${AROUTER_DOCKER_CONTEXT:?Set AROUTER_DOCKER_CONTEXT to the production Docker context}"
compose_file="${AROUTER_PROD_COMPOSE_FILE:?Set AROUTER_PROD_COMPOSE_FILE to the production Compose file}"
service="${AROUTER_PROD_SERVICE:?Set AROUTER_PROD_SERVICE to the Compose service name}"

[[ -f "$compose_file" ]] || die "Compose file not found: $compose_file"
command -v jq >/dev/null || die "jq is required to validate the resolved Compose image"
command -v curl >/dev/null || die "curl is required for the health checks"

docker --context "$docker_context" context inspect >/dev/null \
  || die "Docker context is not available: $docker_context"
docker --context "$docker_context" compose version >/dev/null \
  || die "Docker Compose v2 is not available for context: $docker_context"

dk() {
  docker --context "$docker_context" "$@"
}

compose() {
  dk compose -f "$compose_file" -f "$work_dir/restart.json" "$@"
}

# Keep the operational policy in the script for both provisioning and releases.
work_dir="$(mktemp -d)"
green_name="${service}-green"
green_started=0
nginx_on_green=0
cleanup() {
  rm -rf -- "$work_dir"
  if [[ "$green_started" == 1 ]] \
     && dk inspect "$green_name" >/dev/null 2>&1; then
    if [[ "$nginx_on_green" == 0 ]]; then
      dk rm -f "$green_name" >/dev/null 2>&1 || true
    else
      printf 'production.sh: NOTE: nginx is serving %s — green left running for manual recovery\n' \
        "$green_name" >&2
    fi
  fi
}
trap cleanup EXIT

jq -n --arg service "$service" '{services: {($service): {restart: "always"}}}' \
  > "$work_dir/restart.json"

if [[ "$action" == provision ]]; then
  container_id="$(compose ps --all --quiet "$service")" \
    || die "compose ps failed for service '$service'"
  [[ -n "$container_id" && "$container_id" != *$'\n'* ]] \
    || die "Provisioning requires exactly one existing container for '$service'; use deploy for a new installation"
  image="$(dk inspect --format '{{.Config.Image}}' "$container_id")" \
    || die "cannot inspect the existing container"
  export AROUTER_IMAGE="$image"
  deploy_sha="installed image"
else
  git -C "$root_dir" fetch --quiet origin main
  deploy_ref="${AROUTER_DEPLOY_SHA:-origin/main}"
  deploy_sha="$(git -C "$root_dir" rev-parse --verify "${deploy_ref}^{commit}")" \
    || die "Cannot resolve deployment commit: $deploy_ref"
  git -C "$root_dir" merge-base --is-ancestor "$deploy_sha" origin/main \
    || die "Deployment commit $deploy_sha is not on origin/main"

  image="${AROUTER_IMAGE:-arouter:$deploy_sha}"
  export AROUTER_IMAGE="$image"
fi

configured_image="$(compose config --format json | jq -r --arg service "$service" \
  '.services[$service].image // empty')" \
  || die "compose config failed for '$compose_file'"
[[ -n "$configured_image" ]] || die "Compose service '$service' has no image"
[[ "$configured_image" == "$image" ]] \
  || die "Compose service '$service' resolves to '$configured_image', expected '$image' (set image: \${AROUTER_IMAGE})"

if [[ "$action" == deploy || "$action" == bluegreen ]]; then
  build_dir="$work_dir/build"
  mkdir "$build_dir"
  git -C "$root_dir" archive "$deploy_sha" | tar -x -C "$build_dir"

  printf 'Building %s from %s\n' "$image" "$deploy_sha"
  dk build --pull --tag "$image" "$build_dir"
fi

# The daemon binds its listener a few seconds after the container starts
# (config load + initial discovery poll), so poll instead of probing once.
poll_healthz() { # $1 = container id or name
  local _attempt
  for _attempt in $(seq 1 20); do
    if dk exec "$1" curl --max-time 5 --fail --silent --show-error \
      http://127.0.0.1:3929/healthz >/dev/null 2>&1; then
      return 0
    fi
    sleep 3
  done
  return 1
}

reconcile_service() { # (re)create the Compose service with $AROUTER_IMAGE and check health
  printf 'Reconciling production service %s\n' "$service"
  compose up --detach --no-deps "$service"
  local container_id policy
  container_id="$(compose ps --quiet "$service")" \
    || die "compose ps failed for service '$service'"
  [[ -n "$container_id" ]] || die "No container found for service '$service' after up"
  policy="$(dk inspect --format '{{.HostConfig.RestartPolicy.Name}}' "$container_id")"
  [[ "$policy" == always ]] || die "Restart policy was not applied"
  if ! poll_healthz "$container_id"; then
    compose logs --tail 100 "$service" >&2 || true
    return 1
  fi
  printf 'Service %s healthy on image %s\n' "$service" "$AROUTER_IMAGE"
}

bluegreen() {
  local nginx_conf nginx_container vhost nginx_port
  nginx_conf="${AROUTER_NGINX_CONF_FILE:?Set AROUTER_NGINX_CONF_FILE to the nginx conf with the upstream}"
  nginx_container="${AROUTER_NGINX_CONTAINER:?Set AROUTER_NGINX_CONTAINER to the nginx container name}"
  vhost="${AROUTER_VHOST:?Set AROUTER_VHOST to the public vhost used for probing}"
  nginx_port="${AROUTER_NGINX_PORT:-80}"

  [[ -f "$nginx_conf" ]] || die "nginx conf not found: $nginx_conf"
  dk inspect "$nginx_container" >/dev/null 2>&1 \
    || die "nginx container not found: $nginx_container"
  [[ "$(dk inspect --format '{{.State.Running}}' "$nginx_container")" == true ]] \
    || die "nginx container is not running: $nginx_container"
  grep -q 'resolver' "$nginx_conf" \
    || die "$nginx_conf has no 'resolver' directive — variable upstreams need runtime DNS"
  local occurrences
  occurrences="$(grep -o "http://$service:" "$nginx_conf" | wc -l || true)"
  [[ "$occurrences" == 1 ]] \
    || die "expected exactly one 'http://$service:' upstream in $nginx_conf, found $occurrences"

  local blue_id
  blue_id="$(compose ps --quiet "$service")" \
    || die "compose ps failed for service '$service'"
  [[ -n "$blue_id" && "$blue_id" != *$'\n'* ]] \
    || die "bluegreen requires exactly one running container for '$service' (use deploy for a new installation)"
  dk inspect "$green_name" >/dev/null 2>&1 \
    && die "container $green_name already exists — remove it (docker rm -f) before deploying"

  # ── green: clone the running service container (network, volumes, env,
  # user, entrypoint, cmd) but with the new image, no restart policy and no
  # published host ports (those stay on blue until the Compose recreate).
  local old_image network user env_file
  old_image="$(dk inspect --format '{{.Config.Image}}' "$blue_id")" \
    || die "cannot inspect the running container"
  network="$(dk inspect --format '{{json .NetworkSettings.Networks}}' "$blue_id" | jq -r 'keys[0]')" \
    || die "cannot resolve the network of the running container"
  [[ -n "$network" ]] || die "cannot resolve the network of the running container"
  user="$(dk inspect --format '{{.Config.User}}' "$blue_id")" \
    || die "cannot inspect the running container's user"
  env_file="$work_dir/green.env"
  dk inspect --format '{{json .Config.Env}}' "$blue_id" | jq -r '.[]' > "$env_file" \
    || die "cannot read the running container's environment"
  chmod 600 "$env_file"

  local -a binds entrypoint cmd run_args
  local clone_json
  clone_json="$(dk inspect --format '{{json .HostConfig.Binds}}' "$blue_id")" \
    || die "cannot read the running container's mounts"
  mapfile -t binds < <(jq -r 'if . then .[] else empty end' <<<"$clone_json")
  clone_json="$(dk inspect --format '{{json .Config.Entrypoint}}' "$blue_id")" \
    || die "cannot read the running container's entrypoint"
  mapfile -t entrypoint < <(jq -r 'if . then .[] else empty end' <<<"$clone_json")
  clone_json="$(dk inspect --format '{{json .Config.Cmd}}' "$blue_id")" \
    || die "cannot read the running container's command"
  mapfile -t cmd < <(jq -r 'if . then .[] else empty end' <<<"$clone_json")
  (( ${#entrypoint[@]} <= 1 )) \
    || die "unsupported multi-part entrypoint on the running container: ${entrypoint[*]}"

  run_args=(--detach --name "$green_name" --network "$network" --env-file "$env_file")
  [[ -n "$user" ]] && run_args+=(--user "$user")
  local bind
  for bind in "${binds[@]}"; do
    run_args+=(-v "$bind")
  done
  (( ${#entrypoint[@]} == 1 )) && run_args+=(--entrypoint "${entrypoint[0]}")
  run_args+=("$image" "${cmd[@]}")

  printf 'Starting %s from %s (old: %s)\n' "$green_name" "$image" "$old_image"
  dk run "${run_args[@]}" >/dev/null \
    || die "failed to start $green_name (nothing was touched)"
  green_started=1

  printf 'Waiting for %s healthz\n' "$green_name"
  poll_healthz "$green_name" || die "$green_name never became healthy — nothing was touched"

  # ── probing: every request through the public vhost must succeed for the
  # whole window. The prober runs on this host against nginx's published port.
  probe() {
    curl -sf --max-time 3 -H "Host: $vhost" "http://127.0.0.1:$nginx_port/healthz" >/dev/null
  }
  probe || die "baseline probe through nginx failed — check nginx/$vhost before deploying"

  local probe_failures
  probe_failures="$work_dir/probe-failures"
  : > "$probe_failures"
  (
    while :; do
      curl -sf --max-time 2 -H "Host: $vhost" "http://127.0.0.1:$nginx_port/healthz" >/dev/null 2>&1 \
        || printf '%s vhost request failed\n' "$(date -u +%FT%TZ)" >> "$probe_failures"
      sleep 0.25
    done
  ) &
  local probe_pid
  probe_pid=$!

  # ── cutover: nginx → green (reload is graceful; in-flight requests finish
  # on the old workers), then the Compose recreate happens behind green.
  nginx_exec() {
    dk exec "$nginx_container" "$@"
  }
  cp "$nginx_conf" "$work_dir/nginx.conf.bak"
  sed -i "s|http://$service:|http://$green_name:|" "$nginx_conf" \
    || die "failed to rewrite the nginx upstream — conf backed up at $work_dir/nginx.conf.bak"
  if ! nginx_exec nginx -t >/dev/null 2>&1 || ! nginx_exec nginx -s reload >/dev/null; then
    cp "$work_dir/nginx.conf.bak" "$nginx_conf"
    nginx_exec nginx -t >/dev/null && nginx_exec nginx -s reload >/dev/null || true
    die "nginx failed to switch to $green_name — conf restored, nothing else touched"
  fi
  nginx_on_green=1
  sleep 2
  probe || die "vhost not healthy on green after cutover — nginx is serving $green_name (left running); resolve manually"

  # ── durable swap: recreate the Compose service with the new image. Users
  # keep being served by green, so this recreate causes no downtime.
  if ! reconcile_service; then
    printf 'production.sh: new image unhealthy after cutover — rolling back to %s\n' "$old_image" >&2
    export AROUTER_IMAGE="$old_image"
    if reconcile_service; then
      cp "$work_dir/nginx.conf.bak" "$nginx_conf"
      nginx_exec nginx -t >/dev/null && nginx_exec nginx -s reload >/dev/null
      nginx_on_green=0
      die "deploy failed; rolled back to $old_image (green will be removed)"
    fi
    die "deploy failed AND rollback failed; nginx is serving $green_name (left running) — resolve manually"
  fi

  # ── flip back to the Compose-managed container and retire green.
  cp "$work_dir/nginx.conf.bak" "$nginx_conf"
  nginx_exec nginx -t >/dev/null && nginx_exec nginx -s reload >/dev/null
  nginx_on_green=0
  sleep 2
  probe || die "vhost not healthy after flipping back to $service"

  kill "$probe_pid" 2>/dev/null || true
  wait "$probe_pid" 2>/dev/null || true
  local failures
  failures="$(wc -l < "$probe_failures")"
  if [[ "$failures" != 0 ]]; then
    cat "$probe_failures" >&2
    die "deploy completed but $failures vhost probe request(s) failed — investigate"
  fi

  dk rm -f "$green_name" >/dev/null
  green_started=0
  compose ps "$service"
  printf 'Blue/green deployment healthy: %s %s -> %s, zero dropped requests\n' \
    "$service" "$old_image" "$image"
}

if [[ "$action" == bluegreen ]]; then
  bluegreen
else
  reconcile_service
fi

printf 'Deployment healthy: %s (%s)\n' "$service" "${deploy_sha:-$image}"
