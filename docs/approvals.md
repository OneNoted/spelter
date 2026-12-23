# Review a deployment

## Protecting plans and approvals

For a trial run, use a fresh stage and a private review directory, and a
new path for each plan and receipt; Spelter refuses to overwrite either.
After review, keep the approved digest and access policy apart from the
plan.

In CI, take `--expect` from a trusted approval record: a digest from the
same untrusted party as the plan proves nothing about who approved it. A
policy generated from an incoming change also authorizes that change, so
keep the reviewed policy in a protected place and compare future plans
against it. Keep the plan and artifacts available to the applying host.
Treat plans as private: they hold public inputs, addresses, source paths
and credential fingerprints.

## Receipts and closed pipes

In automation, `--receipt FILE` keeps a complete result even when a reader
of stdout exits early. A closed report pipe neither undoes a successful
apply nor turns a policy refusal into success. Interactive approval and
`deploy --yes` both stop if the plan cannot be displayed. `state export`
fails if its output pipe closes before the archive is written.

## Review a partial deployment

The digest pins the [selection](stacks.md#partial-deployments) and what it
knows of other consumers, and apply cannot widen it. Omission never
requests deletion here. Stored and declared dependencies block
replacement, cleanup or removal under an omitted consumer: include it or
plan the full stack. An in-place update can still affect callers, so check
`explain ID` on the full graph first. Destroy always covers the stage.

## Dependencies and removals

In [Links](../examples/links/README.md), redirect receives the Redis
publisher key as `clicks.password` in [storage.rs](../examples/links/src/storage.rs),
and Redis itself needs the key to configure users. Review edges without
bindings too: they can carry inputs or impose startup order.

A declaration graph runs the program and shows possible impact. A saved
plan shows concrete targets and changes without running the declaration.

In `plan --json`, check `access.requires_review` and unresolved grants.
Review `changes[].removals`, the physical generations, destinations and
dispositions, apart from the desired graph. A deletion before replacement
can mean downtime, and an old generation may be in another account.

## What the policy permits

A `spelter.permissions.v1` policy applies to one stack and stage, and both
sides must be resolved:

- Each requested resource must match the approved kind, provider
  configuration, schema version, destination, physical target and lookup
  mode.
- Each binding's complete allow statement is compared. Informal labels like
  “read” are ignored.
- Provider-specific access must be reported and match exactly. A missing
  report fails closed.
- Named credentials and imported values, stack outputs included, must go to
  approved fields.

Removing a resource, a whole binding or a credential route can shrink the
requested set. Editing a statement, even narrowing it, needs another
review. The checker does no IAM or RBAC inference. The permission file
alone cannot authorize a deployment: plan approval still covers the exact
operations, code, inputs and deletions.

### Prove a property of the declaration

Run `cargo spelter prove --stage demo` with a trusted `spelter.lean` in the
project root, or pass a file before `--stage`. See
[Notes](../examples/notes/spelter.lean) and [Jobs](../examples/jobs/spelter.lean).
Both the project and the policy can run code, so protect the policy in CI.
The [proof](../crates/spelter-engine/proof/README.md) covers declared access
as reported: unknown requests grant every modeled action on every target,
and providers can under-report. A proof establishes neither effective
access nor approval, so keep the resolved policy and digest checks.

### Inspect a refusal

Check the exit status and `policy_verdict.authorized` from
`verify FILE --policy access.json --json`, and compare the two permission
files statement by statement. Apply refuses before any write. An unreadable
plan or policy can fail before any JSON is written.

## What gets pinned

Graph inspection can skip building, but reviewing an artifact needs its
bytes. An open document can refer to callbacks by number within the
declaring process, and state stores their results. Values derived from
secrets stay private. Pinning a result does not make the native declaration
reproducible.

`document --closed` materializes builds and rejects remaining callbacks,
process-local secret values and native actions. Use named secret sources the
applying host can resolve, registering a custom reader there with
`Stack::provide_secret::<MySource>()`. To accept an external document
through `App::review_document`, register every permitted source and check
the destinations before review; unregistered inputs get no environment
fallback on that path.

Named secrets show their source, and held values only `<secret>`. A private
generated value cannot be approved in a permission statement. Literal text
is escaped so it cannot pass for a secret reference, but in a provider's own
additional report a copied secret and a literal `<secret>` can still look
the same, so check the plan's value lines. Changing surrounding text needs
review. Rotating a value under the same name leaves the permission unchanged,
while a saved plan pins the value. Review older statements again if they
omitted names or surrounding text.

If an input needs a new resource's output, the provider must forecast it
accurately or you must deploy the prerequisite first. The refusal names the
value that is missing. Adoption, including a
replacement that would take over an existing target, needs a separate
ownership decision; saved plans refuse it. Ordinary plans can still show
conditional work.

`plan --out` saves the closed document, the deployment executable's digest,
the state address, base row digests and removal policies, the digests of
stack outputs and imported values, secret fingerprints, sealed inputs and
source locations. Each authorized operation binds the resource, generation,
action, provider, destination, physical target, input and access digests,
and replacement order. Provider-reported artifacts must be pinned; keep
them in place. Rebuilding a different executable needs another review.

The Lambda, Kubernetes image and Worker providers check the artifacts a
change needs while planning, including the locked review, and check the
bytes again before use, so an absent package can stop a deployment before
any upstream create. The engine can require declared digests, but each
provider must verify that the bytes it uses match.

`apply` checks the supplied digest, backend and executable, locks the stage,
and works out each reviewed step again at its reviewed identity against
freshly observed targets:

- A step that would now do more, such as another action, target or inputs,
  stops the deployment before any write. So do stack outputs someone else
  wrote since review.
- Before the first checkpoint it also compares the displayed changes,
  protection and retention included. It checks all remaining operations
  before writing and each effect again at dispatch.
- A changed destination or credential, a new operation or an unexpected
  owner stops the deployment.
- If an update target disappears, the old approval cannot recreate it. A
  fresh plan shows a create, or refuses if the provider needs an explicit
  recovery.

If a service changes after preflight, earlier operations may already be
done. Providers must still enforce ownership and concurrency at the service.

A retry recognizes state checkpointed under the same approval; keep the same
plan, executable, state and artifacts. An effect that lost its
acknowledgement can run again. If an earlier attempt already wrote the stack
outputs and a lookup they use now returns another value, the retry stops
and asks for a new plan, since the review showed the old value. A
confirmed create or update that later drifts needs a fresh review. Never
erase state to get past a conflict.

The receipt lists earlier writes with durable confirmations in `previous`,
this attempt's locked plan in `requested` and its confirmations in
`effects`. A deletion removes its row, so later receipts have no durable
entry for it; keep each receipt for audit. The check relies on the state
store and cannot prevent replay after an older snapshot is restored or the
stage is discarded.

## What Lean checks

Use [Lean 4.35.0](../crates/spelter-engine/proof/lean-toolchain); with elan,
`elan toolchain install leanprover/lean4:v4.35.0`. Without `--proof` only
the Rust checks run.

With `--proof`, the [host](../crates/spelter-engine/src/engine/approval/proof.rs)
sends data to the [Lean checker](../crates/spelter-engine/proof/Approval.lean),
which never evaluates source supplied in a plan. Lean checks exact effect
coverage, uniqueness, supplied durable confirmations, completion and policy
coverage. It cannot recover missing checkpoints. `scripts/check proof` runs
the [theorems](../crates/spelter-engine/proof/Checks.lean) and the Rust
agreement tests.

`verify FILE` checks the saved records offline. `verify` without a file
plans the current stack, which can build code and contact providers.
`--receipt` checks one invocation; a retry can have fewer effects than the
initial approval. A receipt is unsigned and cannot show that the service
performed a write or that a native client made no extra calls.

The proof covers the comparison of projected records. It trusts the Rust
projection, hashing, executable, state, provider observations and host. A
native app can run code at startup, even before a CLI command, so never run
an untrusted app with deploy credentials. For a stricter boundary, run an
independently built host with a narrow input format and service account,
like the [Kubernetes settings host](../crates/spelter-kubernetes/examples/settings_host.rs)
and the [Cloudflare publisher](../crates/spelter-cloudflare/proof). Their
limits depend on independently controlled inputs and credentials, and a
native provider with broader authority can bypass them.
