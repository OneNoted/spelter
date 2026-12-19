# Review a deployment

Use `deploy` for a change you can review in your terminal. Use `plan --out`
when another person or process needs to inspect an exact set of operations
before they run. The same [provider](providers.md) implements both paths.

## Try it on two files

Install the [Cargo command](../README.md#try-it) first. This example uses
`jq` and [Lean 4.35.0](../crates/spelter-engine/proof/lean-toolchain).
With elan, install the pinned toolchain with
`elan toolchain install leanprover/lean4:v4.35.0`. Omit `--proof` to run the
Rust checks alone.

From the repository root, choose a fresh stage and a private review directory.

```sh
cd examples/files
review=$(mktemp -d)
cargo spelter plan --stage review --out "$review/files.plan" --json > "$review/summary.json"
jq '{approval, effects}' "$review/summary.json"
cargo spelter graph --plan "$review/files.plan"
cargo spelter explain Greeting --field bytes --plan "$review/files.plan"
cargo spelter permissions "$review/files.plan" --json > "$review/access.json"
jq . "$review/access.json"
```

Read the two absolute paths, actions, proposed inputs and grants. In this
local example, you produced the plan yourself. After reviewing it, keep
the approved digest and access policy separately from the plan.

```sh
approved=$(jq -r .approval "$review/summary.json")
cargo spelter verify "$review/files.plan" --expect "$approved" --policy "$review/access.json" --proof
cargo spelter apply "$review/files.plan" --expect "$approved" --policy "$review/access.json" --proof --receipt "$review/result.json"
cargo spelter verify "$review/files.plan" --expect "$approved" --policy "$review/access.json" --proof --receipt "$review/result.json"
jq '.effects | map({action, target})' "$review/result.json"
```

Expect two creates. Apply the same file again. Expect zero operations. Use a fresh path for each plan and receipt.
Spelter refuses to overwrite either.

```sh
cargo spelter apply "$review/files.plan" --expect "$approved" --policy "$review/access.json" --proof --receipt "$review/retry.json"
cargo spelter plan --stage review --destroy --out "$review/remove.plan" --json > "$review/remove.json"
jq '.effects | map({action, target})' "$review/remove.json"
```

After reviewing both deletions, clean up the stage.

```sh
cargo spelter apply "$review/remove.plan" --expect "$(jq -r .approval "$review/remove.json")" --proof
```

In CI, take `--expect` from a trusted approval record. A digest supplied
by the same untrusted party as the plan proves nothing about who approved
it. A policy generated from an incoming change also authorizes that change.
Keep the reviewed policy in a protected location and compare future plans
against it. Keep the plan and artifacts available to the applying host.
Treat plans as private. They contain public inputs, addresses, source
paths and credential fingerprints.

For automation, use `--receipt FILE` to keep a complete result even when
a reader of stdout exits early. A closed report pipe does not undo a
successful apply or change a policy refusal into success. An interactive
approval still requires the plan to be displayed. `deploy --yes` also
stops if it cannot display the plan. `state export` fails if its output
pipe closes before the archive is written.

## Review a partial deployment

Use `plan --include Greeting --out FILE` to review a
[selection](stacks.md#deploy-part-of-a-stack). The digest pins that selection
and information about other consumers. Apply cannot widen it. Omission
never requests deletion here. Stored and declared dependencies block
replacement, cleanup or removal under an omitted consumer. Include it or
plan the full stack. An in-place update can still affect callers. Check
`explain ID` on the full graph first. Destroy always covers the stage.

## Follow a dependency

From [examples/links](../examples/links/README.md), follow the Redis
publisher key without a cluster.

```sh
cargo spelter explain management/Service --field name
cargo spelter permissions --json
```

```sh
cargo spelter graph --json | jq -r '
  .nodes as $nodes
  | .edges[] | select(.to == "events-publisher")
  | .from as $workload | .bindings[] as $field
  | $nodes[$workload].sources[] | select(.binding == $field)
  | [$workload, $field, .file, .line] | @tsv
'
```

This finds `clicks.password` on redirect in [storage.rs](../examples/links/src/storage.rs).
Redis itself needs the key to configure users. Keep edges without bindings
too. They can carry inputs or impose startup order.

Edges point from consumers to dependencies. Inputs map attribute paths
to JSON pointers. Sources identify declarations and binding fields.
`explain --field` follows matching references on the first hop, then
all downstream consumers and outputs. A declaration graph runs the program
and shows possible impact. Use the saved plan for concrete targets and
changes without invoking the declaration closure.

Check `access.requires_review` and unresolved grants in `plan --json`.
Review `changes[].removals` separately from the desired graph. It lists
physical generations, destinations and disposition. A deletion before
replacement can mean downtime. An old generation may be in another account.

### What the policy permits

A `spelter.permissions.v1` policy applies to one stack and stage. Both
sides must be resolved. Each requested resource must have the approved
kind, provider configuration, schema version, destination, physical
target and lookup mode. For each binding, Spelter compares the complete
allow statement. It ignores informal labels like “read”. Provider-specific
access must be reported and match exactly. A missing report fails closed.

A named credential or imported value must go to an approved field. This
also covers stack outputs. Removing a resource, a whole binding or a
credential route can reduce the requested set. Editing a statement,
including narrowing it, needs another review. The checker does no IAM or
RBAC inference. Separate plan approval is still required for the exact
operations, code, inputs and deletions. The permission file alone cannot
authorize deployment.

### Prove a property of the declaration

Run `cargo spelter prove --stage demo` with a trusted `spelter.lean`
in the project root or pass a file before `--stage`. See
[Notes](../examples/notes/spelter.lean) and [Jobs](../examples/jobs/spelter.lean).
Both the project and the policy can execute code. Protect the policy in CI.
The [proof](../crates/spelter-engine/proof/README.md) concerns declared
access as reported. Unknown requests grant every modeled action on every
target. Providers can under-report. A proof establishes neither effective
access nor approval. Keep the resolved policy and digest checks.

### Inspect a refusal

Check the exit status and `policy_verdict.authorized` from
`verify FILE --policy access.json --json`. Compare the two permission files
for exact statements. Apply refuses before writes. An unreadable plan or
policy may fail before any JSON is available.

## What gets pinned

Graph inspection can skip building. Reviewing an artifact requires its bytes.
An open document can refer to callbacks by number within the declaring
process. State stores their results. Values derived from secrets stay
private. Pinning a result does not make the native declaration reproducible.

`document --closed` materializes builds and rejects remaining callbacks,
process-local secret values and native actions. Use named secret sources
resolvable by the applying host. For a custom reader, register it on
the host with `Stack::provide_secret::<MySource>()`. When you accept an
external document through `App::review_document`, register every permitted
source explicitly and validate the destinations before review. No ambient
environment fallback is allowed for unregistered inputs on that path.

Named secrets show their source. Held values show only `<secret>`.
A private generated value cannot be approved in a permission statement.
Literal text is escaped to distinguish it from secret references. In a
provider's own additional report, a copied secret and literal `<secret>`
can still look identical. Check the plan's value lines. Changing surrounding
text needs review. Rotating a value under the same name leaves the permission
unchanged but a saved plan pins the value. Review older statements again if
they omitted names or surrounding text.

If an input needs a new resource's output,
the provider must forecast it accurately or you must deploy the prerequisite
first. Adoption requires a separate ownership decision, including for
a replacement that would take over an existing target. Saved plans refuse
that transfer. Ordinary plans can still show conditional work.

`plan --out` saves the closed document, deployment executable digest, state
address, base row digests and removal policies, imported values' digest, secret fingerprints,
sealed inputs and source locations. Each authorized operation binds the
resource, generation, action, provider, destination, physical target,
input and access digests, and replacement ordering. Provider-reported
artifacts must be pinned. Keep immutable artifacts in place. Rebuilding
a different executable requires another review.

The Lambda, Kubernetes image and Worker providers check the artifacts
needed for a change while planning, including during the locked review.
They check the bytes again before use. An absent package can stop a
downstream deployment before any upstream creates. This depends on the
provider. The common engine can require declared digests, while a
provider must verify that the bytes it uses actually match.

`apply` checks the supplied digest, backend and executable. It locks the
stage, observes the targets again and recomputes the plan. Before the
first checkpoint, it also compares the displayed changes, including
changes to protection and retention. It checks all remaining operations
before starting writes and checks individual effects again at dispatch.
A changed destination, changed credential, new operation
or unexpected owner stops the deployment. If an update target disappears,
the old approval cannot recreate it. A fresh plan shows a create, or
refuses if the provider requires an explicit recovery. If a service changes after
preflight, earlier operations can already have completed. Providers must
still enforce ownership and concurrency at the service.

A retry recognizes state checkpointed under the same approval. Keep the
same plan, executable, state and artifacts. An effect that lost its
acknowledgement can run again. A confirmed create or update that later
drifts needs a fresh review. Never erase state to get past a conflict.

The receipt lists earlier writes with durable confirmations in `previous`,
this attempt's locked plan in `requested` and its confirmations in `effects`.
Deletion removes its row, so subsequent receipts have no durable entry for
that deletion. Keep each receipt for audit. The check relies on the state
store. It cannot prevent replay after restoring an older state snapshot
or discarding the stage.

## What Lean checks

With `--proof`, the [host](../crates/spelter-engine/src/engine/approval/proof.rs)
sends data to the [Lean checker](../crates/spelter-engine/proof/Approval.lean).
The checker never evaluates source supplied in a plan.

Lean checks exact effect coverage, uniqueness, supplied durable confirmations,
completion and policy coverage. It cannot recover missing checkpoints.
Run `scripts/check proof` for the [theorems](../crates/spelter-engine/proof/Checks.lean)
and Rust agreement tests.

`verify FILE` checks the saved records offline. `verify` without a file
plans the current stack, which can build code and contact providers.
`--receipt` checks one invocation. A retry can have fewer effects than the
initial approval. A receipt is unsigned. It cannot establish that the
service performed a write or that a native client made no extra calls.

The proof covers the comparison of projected records. It trusts the Rust
projection, hashing, executable, state, provider observations and host.
An arbitrary native app can run code at startup, even before a CLI command.
Never run an untrusted app with deploy credentials. For a stricter
boundary, run an independently built host with a narrow input format and
service account. See the [Kubernetes settings host](../crates/spelter-kubernetes/examples/settings_host.rs)
and the [Cloudflare publisher](../crates/spelter-cloudflare/proof). Their
restrictions depend on independently controlled inputs and credentials.
A native provider with broader authority can bypass them.
