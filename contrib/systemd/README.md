# Weekly ranking refresh (plan §Weekly refresh and activation)

These units drive the publication half of the weekly ranking refresh:
they take validated input bundles produced by the evaluation pipeline
(`arouter rank build`-compatible JSON, one per route) and run
`arouter rank apply` — single-run lock, strict validation, atomic
`rankings.auto.json` swap, bounded history. The evaluation half
(discovery, price refresh, bounded evaluation runs) is the operator
pipeline that writes the bundles; `refresh`-command automation of that
half is tracked in the plan as remaining work.

## Why these properties

- `Persistent=true`: missed runs (host down) fire once on the next boot —
  the schedule never silently skips a week.
- `RandomizedDelaySec`: spreads load if several machines run this.
- The service never signals or restarts the daemon: publication is
  atomic and serving picks the file up on its next rebuild (SIGHUP /
  config change). A failed run leaves the previous rankings intact.
- `arouter rank apply` takes an exclusive lock on
  `<state_dir>/ranking.lock` (non-blocking, holder pid recorded), so the
  timer, a manual `rank apply`, and `rank rollback` can never interleave
  their add-then-swap sequences. A crashed holder releases the lock via
  the OS.

## Install

Adjust paths, then:

```sh
sudo cp arouter-rank-refresh.service arouter-rank-refresh.timer \
  /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now arouter-rank-refresh.timer
```

The units assume the production layout from `docs/production-deployment.md`
(arouter runs in Docker; the timer `exec`s into the compose service).
For a native install, replace the `ExecStart` with a direct
`/usr/local/bin/arouter rank apply ...` and drop the
`docker compose exec` wrapper.

## Rollback

The same lock guards `arouter rank rollback <snapshot-id>`, which
restores routes from `<state_dir>/ranking-history/` after revalidating
them against the *current* config (access and pricing checks still
apply — rollback restores ranking data, never permissions).
