# Task-route production rollout

## Goal

Make evidence-backed task routes usable in production and Pi while retaining
legacy grade/group aliases. Rollout is complete when Pi can use a verified task route and the existing session still works through its legacy alias.

## Operating rules

- Ask permission before inspecting or changing production, Pi configuration,
  Docker services, networking, or anything outside this repository.
- Separate approval for read-only inventory from approval for changes.
- Never expose credentials in output, documentation, or ranking artifacts.
- Keep HTTP: traffic is internal; HTTPS work is out of scope.
- Preserve the legacy route serving this assistant session during transition.
- Do not restart or replace the router without an explicitly approved cutover plan.
- Synthetic test fixtures are not production evaluation evidence.

## 1. Inventory the current setup

- [ ] Obtain approval for a read-only inventory.
- [ ] Inspect production model/group configuration, without revealing credentials.
- [ ] Query live model-list endpoints for relevant pools/profiles.
- [ ] Inspect Pi's configured aliases and default.
- [ ] Record deployed version, available candidates, pools, and existing aliases.

**Done when:** we have an accurate inventory and have changed nothing.

## 2. Agree on the initial task routes

- [ ] Propose a small initial set:
  - `arouter-coding-best`
  - `arouter-coding-balanced`
  - `arouter-coding-cheap`
- [ ] Identify candidate models, supported pools, and access constraints.
- [ ] Explain which legacy aliases remain available (all existing ones initially).
- [ ] Identify unsupported combinations rather than silently expanding access.
- [ ] Obtain approval for the route-to-candidate proposal.

Security-investigation and latency policies stay out of the initial rollout
unless adequate evidence and methodology are available. The current selector accepts only the paid `ondemand` pool and rejects
`security-investigation`. Confirm the deployed version supports the proposed routes
and that the Pi caller is authorized for paid requests.

**Done when:** the initial route scope and candidate set are approved.

## 3. Produce honest ranking inputs

- [ ] Configure exact offering/variant mappings and explicit pricing.
- [ ] Identify existing evaluations suitable for the candidates and task.
- [ ] If evaluation runs are needed, agree on fixtures, methodology, and a
  spending cap before contacting providers.
- [ ] Record evidence provenance, coverage, freshness, and uncertainty without
  inventing favorable values for missing data.
- [ ] Use controlled evaluations with full recipe coverage, enough samples,
  and numeric uncertainty. Check the evidence timestamps against the rollout date.
- [ ] Run `arouter rank explain BUNDLE` for each route. Run
  `arouter rank shadow --config CONFIG BUNDLE...` against the proposed mappings.
  Inspect candidate order and exclusions. Hold any route with zero eligible
  candidates. These commands consume the original input bundles.
- [ ] Explain selections, exclusions, quality floors, and cost differences.
- [ ] Resolve any activation-validation gaps that affect this concrete rollout.

**Done when:** approved routes have publishable, traceable ranking inputs—not
synthetic scores copied from tests.

## 4. Activate the routes

- [ ] Obtain approval for the exact configuration and publication changes.
- [ ] Back up production configuration and active rankings.
- [ ] Prepare a concrete rollback procedure that preserves legacy routing.
- [ ] Verify reload behavior before relying on it; prefer reload over container
  replacement where supported.
- [ ] Record the snapshot ID for each previously active route and whether
  `[ranking] task_routes` was enabled. Keep backups in a restricted location.
- [ ] From inside the production container, run
  `arouter rank apply --config /etc/arouter/arouter.toml BUNDLE...` with the
  **complete desired route set**. Apply replaces the active file. Omitting an
  existing route removes it on reload. Use container-visible bundle paths.
- [ ] Set `task_routes = true` in the host-mounted config's `[ranking]` table
  and trigger the approved reload. Confirm the container sees the intended config.
- [ ] Verify listings and exercise the new routes with bounded smoke tests.
- [ ] Confirm legacy routes, scope restrictions, pool boundaries, and budgets
  still behave as expected.
- [ ] Inspect the `task_routes` section of `/status.json` and the Pi caller’s
  `/ondemand/v1/models` listing. Send one budgeted request per approved route
  and check the selected upstream and pool in the response headers.
- [ ] On failure, restore the previous config and full ranking set. Where history
  is available, use `arouter rank rollback --config /etc/arouter/arouter.toml ID...`
  with every previous route ID. For first activation, restore the prior disabled
  setting. Reload and verify the original listing and legacy route before resuming.

**Done when:** the new task routes work in production without breaking the route
serving this assistant session. If a binary deployment is required, stop and
obtain approval for its cutover and recovery plan first.

## 5. Update Pi

- [ ] Obtain approval for the exact Pi configuration changes.
- [ ] Add only verified, working task-route IDs with the correct endpoint paths.
- [ ] Keep the existing HTTP endpoint and legacy aliases.
- [ ] Preserve the current default initially.
- [ ] Test a new route in a separate session.
- [ ] Switch the default only after explicit approval and a successful test.

**Done when:** task routes can be selected and used in Pi, with legacy options
still available.

## 6. Automate after the manual rollout works

- [ ] Automate evidence and price refresh with explicit evaluation-spend limits.
- [ ] Generate and review ranking diffs before enabling automatic application.
- [ ] Adapt the [systemd units](../contrib/systemd/README.md) to the
  [production mounts](production-deployment.md). The sample service specifies
  `/etc/arouter/config.toml`; production mounts `/etc/arouter/arouter.toml`.
  Replace the sample bundle list with the entire approved set.
- [ ] Enable the timer only once a manual run with fresh bundles publishes
  successfully and the daemon loads the expected routes. Monitor publication
  failures and evidence age. The timer runs the publication command only.
- [ ] Verify failed refreshes preserve valid serving state and rollback remains usable.
- [ ] Expand task coverage based on actual evaluation results and usage.

**Done when:** refresh and activation operate reliably without manual assembly.

## Immediate next action

Task 1 only: request approval for the read-only inventory. Writing this plan
is not approval to inspect or modify production or Pi configuration.
