# Production deployment

The production instance is deployed with Docker (confirmed by the operator).
The project repository supplies an image build in `Dockerfile`; it does not
contain the production Compose file or a release workflow. The operational
details that identify the live Compose project must be supplied to `scripts/production.sh` at
deploy time.

## Deploy current `main`

Run this from a checkout with Git access to `origin/main`, Docker Compose v2,
`jq`, and access to the production Docker context. Run it on the production
Docker host, or on a controller where the Compose file and all bind-mounted
host paths are available as expected by that daemon:

```sh
AROUTER_DOCKER_CONTEXT=default \
AROUTER_PROD_COMPOSE_FILE=/home/spike/srv/arouter/docker-compose.yml \
AROUTER_PROD_SERVICE=arouter \
./scripts/production.sh deploy production
```

(The production compose file now declares `image: ${AROUTER_IMAGE:-arouter:0.1.0}`
for the `arouter` service, so a bare `docker compose up` still resolves an image
while `scripts/production.sh` pins the exact commit SHA.)

Replace the example context, Compose path, and service with the production
values. The Compose service must use the image variable:

```yaml
services:
  arouter:
    image: ${AROUTER_IMAGE}
```

`scripts/production.sh` fetches `origin/main`, selects its full commit SHA, builds a clean
source archive as `arouter:<sha>`, checks that the selected Compose service
resolves to that exact image, recreates only that service, and checks
`http://127.0.0.1:3929/healthz` inside the container. It does not print or
require application credentials.

To deploy a specific commit already present on `origin/main`, set
`AROUTER_DEPLOY_SHA=<commit>`. To roll back, set it to the previous known-good
commit and run the same command; the script builds the image from that commit
and recreates the service with its versioned image tag.

## Zero-downtime (blue/green) deploy

`deploy` recreates the service container, which briefly returns 502s through
nginx (stop old → start new → config load + discovery). When nginx fronts the
service — the confirmed production layout — use `bluegreen` instead and no
request is dropped:

```sh
./scripts/production.sh bluegreen production
```

That one command works from `.production.env` at the repo root (gitignored;
copy it from `.production.env.example` — it holds only paths and names, never
credentials). The equivalent explicit form:

```sh
AROUTER_DOCKER_CONTEXT=default \
AROUTER_PROD_COMPOSE_FILE=/home/spike/srv/arouter/docker-compose.yml \
AROUTER_PROD_SERVICE=arouter \
AROUTER_NGINX_CONF_FILE=/home/spike/srv/arouter/nginx/conf.d/arouter.conf \
AROUTER_NGINX_CONTAINER=arouter-nginx-1 \
AROUTER_VHOST=arouter.tmpfile42.cloud \
./scripts/production.sh bluegreen production
```

### What it does

1. Resolves and builds the image exactly like `deploy` (same commit pinning
   and Compose image check).
2. Starts a **green** container (`arouter-green`) with the new image on the
   same network and volumes as the running service, cloning network,
   bind mounts, environment, user, entrypoint and command from the live
   container. Green gets **no** restart policy and **no** published host
   ports — those stay on the blue container until the Compose recreate.
3. Waits for green's `/healthz` before touching anything.
4. Starts a background **prober** that requests `/healthz` through the public
   vhost (via nginx's published port) every 250 ms for the whole window. The
   script fails if a single request is dropped.
5. **Cutover:** rewrites the nginx upstream from `http://arouter:` to
   `http://arouter-green:` (the conf must contain exactly one such reference)
   and reloads nginx — reloads are graceful, in-flight requests finish on the
   old worker processes. Verifies the vhost serves green.
6. **Durable swap:** recreates the Compose service with the new image
   (`compose up -d --no-deps`), exactly as `deploy` does. Users keep being
   served by green, so this recreate causes no downtime. Waits for the new
   container's `/healthz` and verifies the restart policy.
7. **Flip back:** restores the original nginx conf, reloads, verifies the
   vhost, stops the prober, checks the probe log, and removes green.

### Failure semantics

- Before cutover (build, green start, green health): nothing user-visible was
  touched; green is removed and the script exits non-zero.
- Cutover/reload failure: the nginx conf is restored and reloaded, green is
  removed, exit non-zero.
- New image unhealthy after cutover: nginx is still serving the (healthy)
  green container; the script attempts rollback by recreating the Compose
  service with the **old** image and, if healthy, flips nginx back and exits
  with a rollback report. If the rollback also fails, nginx is left serving
  green (kept running) with an explicit manual-resolution message.
- Any dropped vhost request (prober failure) makes the script exit non-zero
  with the failure log, after completing the structural swap.

On unexpected exit the cleanup trap removes green unless nginx is currently
serving it — a green container left behind is always intentional and safe.

### Operational notes

- **nginx prerequisites:** the upstream must be a per-request variable
  (`set $upstream http://arouter:3929;`) with a Docker-embedded-DNS
  `resolver` directive (the confirmed `conf.d/arouter.conf` pattern), so
  flipped upstreams resolve without restarts. The script validates both.
- **Shared state during overlap:** blue and green run concurrently for the
  cutover window and share the state volume. `usage.jsonl` is opened with
  `O_APPEND` and each record is a single-line write, so concurrent appends
  interleave safely. The overlap is minutes at most.
- **Prometheus:** scrapes blue's published `127.0.0.1:3929` throughout; only
  the seconds-long Compose recreate can drop scrapes (never user requests).
- **Rehearsal:** running `bluegreen` while the service already runs the same
  SHA is a harmless drill — Compose does not recreate an unchanged service,
  but green start, cutover, flip-back and probing all execute for real. It is
  a good way to validate the path (and it is how this procedure was tested).
- **Rollback across versions:** `AROUTER_DEPLOY_SHA=<previous-good-commit>
  bluegreen production` builds and blue/greens back to the old commit with
  the same zero-downtime guarantees.

## Container contract

The checked-in Dockerfile builds the release binary with `cargo build
--release --locked`, runs as the unprivileged `arouter` user (UID 1000), exposes
container port `3929`, and starts:

```text
arouter serve --config /etc/arouter/arouter.toml
```

Mount the production config at `/etc/arouter/arouter.toml`. Configure
`server.state_dir` to a persistent writable mount; the process runs as UID
1000. Preserve the production config, state, secrets, port mapping, and restart
policy while updating the image.

## Weekly model ranking publication

The optional systemd timer publishes prebuilt ranking bundles; it does not
discover providers or run evaluations. Follow
[the ranking timer guide](../contrib/systemd/README.md) to install and configure
the service and timer. Before enabling it, configure the input bundle paths in
`contrib/systemd/arouter-rank-refresh.service` for routes with current,
validated evidence. The example currently names `coding-best` and
`hard-tasks-best`; each bundle must match the installed ranking schema and
current model/account mappings.

The service runs `docker compose exec` against the existing production
container, so its Compose path and service name must match this host's actual
deployment. The container's configured `server.state_dir` must be the persistent
state mount (`/var/lib/arouter` in the confirmed layout); `rank apply` writes
the active rankings file and bounded history there. Review the candidate
bundles with `arouter rank explain` and `arouter rank shadow` before scheduling
publication. Publication does not signal or restart the daemon; ranking changes
take effect when arouter next rebuilds its runtime after a reload.

## Values confirmed on the production Docker host

- Docker context: `default` (`unix:///var/run/docker.sock`) — it is the only
  context on this host, and the live Compose project (`arouter`, Compose v5.6.0)
  runs against it.
- Compose file: `/home/spike/srv/arouter/docker-compose.yml`, service `arouter`
  (containers are named `arouter-arouter-1`, `arouter-nginx-1`, …).
- The `arouter` service uses `image: ${AROUTER_IMAGE:-arouter:0.1.0}`.
- Mounts: `./arouter.toml` → `/etc/arouter/arouter.toml` (read-only), named
  volume `arouter-state` → `/var/lib/arouter`, `env_file: arouter.env`.
- Port mapping: `127.0.0.1:3929:3929`; nginx on `:80` proxies to `arouter:3929`.
  Keep this mapping published: the monitoring stack's Prometheus (host
  networking in `~/srv/monitoring`) scrapes `127.0.0.1:3929`.
- In-container health check: `curl -sf http://localhost:3929/status.json`.
- Monitoring split (2026-11-27): the production Compose project no longer
  includes the `prometheus`/`grafana` services. They moved to the sibling
  `monitoring` repo as its own Compose project (`~/srv/monitoring`, deployed
  by its `scripts/production.sh`), taking the `arouter_prom-data` and
  `arouter_grafana-data` volumes with it. Grafana is proxied again by this
  nginx at grafana.tmpfile42.cloud (anonymous **Viewer** instead of the old
  Admin; the monitoring project's grafana joins the `arouter_default`
  network via its `MONITORING_LAN=1` overlay). The `prometheus` vhost
  returns 410 — Prometheus is loopback-only. Backups of the pre-split
  Compose file, nginx conf, and both volumes are in
  `~/srv/backups/monitoring-split-20261127-*/`.

The push of `f75a8c7` to `origin/main` completed and its GitHub CI workflow
passed. That confirms the source state; it does not mean the Docker deployment
has been updated.

## Reconcile availability without deploying a release

Run the repository script against the existing production service:

```sh
AROUTER_DOCKER_CONTEXT=default \
AROUTER_PROD_COMPOSE_FILE=/home/spike/srv/arouter/docker-compose.yml \
AROUTER_PROD_SERVICE=arouter \
./scripts/production.sh provision production
```

This preserves the installed image tag, applies `restart: always` through a
Compose override, starts the service, verifies the effective restart policy,
and waits for `/healthz`. It does not fetch or build a release. Both `provision`
and `deploy` apply this policy; use these script commands for operational
changes so the policy is consistently enforced. Compose retains the existing
configuration, mounts, environment, and ports.

Docker must be enabled at boot on the host (`systemctl is-enabled docker`);
this is already enabled on the production host. With `always`, the container
restarts after process exits and daemon/host restarts, including after a prior
manual stop. An explicit stop remains effective until Docker restarts or the
provisioning command runs. Health checks alone do not restart a hung process.
