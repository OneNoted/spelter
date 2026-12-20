# Shared state for one GitHub deployment

Keep state in a separate D1 database with no binding from the public app.
The state Worker accepts only [fixed operations](../crates/spelter-cloudflare/src/remote/d1/queries.json)
for one stack and stage.

## Bootstrap

1. Create a D1 database for this stack in the domain's account. Pass its
   name to `Website::state_d1`. Log in with Wrangler locally.
2. Pause deployments. For an existing local stage, run
   `cargo spelter state export --stage prod --backend local` into a private
   backup. Run `cargo spelter state migrate --from local --stage prod`.
   Compare the destination export with the backup. After interruption,
   [repeat the migration](../docs/stacks.md#moving-state) before deploying.
3. For a new stage, run `cargo spelter deploy --stage prod` interactively.
   The first deployment needs the rights to create the Worker and attach
   the domain. Check `cargo spelter drift --stage prod`.
4. Copy [wrangler.example.json](wrangler.example.json) to `wrangler.json`
   in this folder, fill in the account, database, stack and repository details,
   and choose a unique Worker name. Get the immutable repository and owner
   IDs with `gh api repos/OWNER/REPO --jq '[.id,.owner.id]'`. Keep the IDs
   as strings. From this folder, run `npm ci --ignore-scripts`, `npm test`
   and `wrangler deploy`. The Worker needs only the D1 binding.
5. Restrict a GitHub `production` environment to the `main` branch. Set
   `SPELTER_STATE_URL` there to the HTTPS origin printed by Wrangler, without
   a trailing slash. Add `CLOUDFLARE_API_TOKEN` scoped to the existing
   application Worker, plus `CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_ZONE_ID`.
   Do not grant the deployment token access to the state Worker, D1,
   account administration or DNS.

[Sharing's workflow](https://github.com/notes-supply/sharing-is-caring/blob/main/.github/workflows/deploy.yml)
is a complete example. Use the same pinned SDK revision for the app
and the publisher. On the trusted Linux runner, run
[`scripts/ci-lean`](../scripts/ci-lean) before the publisher step to install
the [Worker policy’s Lean toolchain](../crates/spelter-cloudflare/proof).
The job needs `id-token: write`. For every request to the
state Worker the publisher asks GitHub for a new short-lived token with
the Worker's origin as audience, since the Worker refuses one older than
five minutes. The Worker
checks [GitHub's signing keys and identity claims](https://docs.github.com/en/actions/reference/security/oidc)
including the immutable repository and owner IDs, workflow path, branch,
event and environment. Pull requests cannot use that identity. Protect
changes to the workflow and the trusted SDK revision on the default branch.
A maintainer able to change that workflow can use its deployment authority.

## Failure and recovery

Each stage is one JSON archive in a D1 row. Keep the entire row within
[D1's row size limit](https://developers.cloudflare.com/d1/platform/limits/).
The stored envelope records protection. Each Worker write must preserve
that envelope exactly once present, including on an otherwise empty stage.
The Worker can install the first envelope. It cannot remove the last
resource or replace the key. Sign in locally with direct D1 access and
unset `SPELTER_STATE_URL` before running any of the following operations.

- `state rewrap` and `state rotate-key` each change the envelope in a
  single update that checks lock ownership.
- `destroy` of a stage with resources, `state delete ID` (alias `state rm ID`)
  on the last resource, and any `deploy` or saved `apply` that removes the
  final row even temporarily require direct access.
- `state migrate --to BACKEND` must clear D1 after copying. The Worker
  also refuses any write of an unkeyed archive with no resource rows,
  including an outputs-only import or deploy.
- `state stages` and manual `state unlock` require administrator access.

A Worker refusal (HTTP 409) means the write was blocked while the caller
still owned the lock. Unlocking cannot resolve it. A provider may already
have deleted an object, or migration may have written the destination.
Pause deployments, inspect drift and the stored rows with direct access,
and finish the same operation before resuming.

An active deploy holds a random lock ID. Every write and release checks
the ID. A crash can leave a lock behind. Confirm the old process has
stopped before unlocking. A stale ID cannot release a newer lock.
After a write that got no answer, the deploy gives up its lock ID and
takes the stage under a new one before it writes again. If another
deploy took or changed the stage meanwhile, the deploy stops. The lock
ID in messages can change during a deploy. A claim that lands after its
deploy released its lock IDs and stopped leaves the stage locked under an
ID nobody holds. Nothing was written under it; unlock it as above, with
the ID a blocked local deployment reports.

```sh
cargo spelter state unlock LOCK_ID --stage prod
cargo spelter drift --stage prod
cargo spelter plan --stage prod
```

Only a local Cloudflare administrator can recover a lock. A blocked local
deployment reports the required ID. A lock fences state writes. It cannot
cancel a provider request already in flight. Inspect drift before retrying.
