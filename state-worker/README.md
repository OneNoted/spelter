# Shared state for one GitHub deployment

A D1 database holds Spelter state. The public application has no binding to
it. A separate Worker accepts reads, lock claims, conditional writes and
releases for one stack and stage. It never accepts SQL from the caller.
The [SQL](../crates/spelter-cloudflare/src/remote/d1/queries.json) is also
used directly by the Rust client when a maintainer signs in to Cloudflare.

## Bootstrap

1. Create a D1 database for this stack in the domain's account. Pass its
   name to `Website::state_d1`. Log in with Wrangler locally.
2. Pause deployments. For an existing local stage, run
   `cargo spelter state export --stage prod --backend local` into a private
   backup. Run `cargo spelter state migrate --from local --stage prod`.
   Compare the next `cargo spelter state export --stage prod` with that
   backup. The transfer verifies the destination before clearing the source.
   If interrupted after the copy, repeat the same migration. Different
   destination contents block a transfer.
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
The job needs `id-token: write`. The publisher gets a
short-lived token with the state Worker's origin as audience. The Worker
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

```sh
cargo spelter state unlock LOCK_ID --stage prod
cargo spelter drift --stage prod
cargo spelter plan --stage prod
```

Only a local Cloudflare administrator can recover a lock. A blocked local
deployment reports the required ID. A lock fences state writes. It cannot
cancel a provider request already in flight. Inspect drift before retrying.

To test two independent clients against a disposable stage in your own D1
database, run the following command from the Spelter checkout.

```sh
SPELTER_TEST_ZONE=example.org SPELTER_TEST_D1=website-state \
  cargo test --locked -p spelter-cloudflare concurrent_deployers -- --ignored
```
