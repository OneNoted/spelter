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

Expect two creates. Apply the same file a second time without a receipt
path. Expect zero operations. Spelter refuses to overwrite an existing
plan or receipt. Use a fresh path for each invocation.

```sh
cargo spelter apply "$review/files.plan" --expect "$approved" --policy "$review/access.json" --proof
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
[selection](stacks.md#deploy-part-of-a-stack). The plan and `verify --json`
mark partial deployments with `"partial": true`. The approval digest covers
the selected resources and the dependency information needed to protect
their other consumers. `apply` takes the selection from the saved plan.
You cannot widen it with a flag.

An omitted resource is never a request to delete it. The engine considers
dependencies in the declaration and in stored generations. If an omitted
consumer still depends on a resource, Spelter blocks replacement, cleanup,
and removal of its dependencies. Include the consumers or use a full plan.
Ordinary in-place changes can still affect callers. Use `explain ID` on
the full graph before approving one.

Partial deployments leave stack outputs at the last full deployment.
Use a full deployment for renames. `plan --destroy` always covers the
whole stage. The [selection tests](../crates/spelter/tests/selection.rs)
exercise excluded dependencies, in-place changes, recovery, and refusals.

## Follow a dependency

From [Links](../examples/links/README.md), try these without a cluster.

```sh
cargo spelter graph --json > graph.json
cargo spelter graph --dot | dot -Tsvg > graph.svg
cargo spelter explain management/Service --field name
cargo spelter permissions --json
```

- In `spelter.graph.v1` an edge points **from a consumer to its dependency**.
  Each entry in `inputs` links an upstream attribute path to a downstream
  JSON pointer. `bindings` records which Rust fields requested access.
  An edge with neither can still impose startup order. In the DOT view,
  field names label binding edges, dotted arrows show ordering, and dashed
  boxes identify read-only lookups.
- `nodes[id].sources` contains file, line and column when reported by the
  SDK. A `binding` names the specific field. `imports` lists references to
  other stages. `lookup` marks a read-only reference. Output references
  live on the graph itself.
- `explain` accepts a logical ID or a scope. `--field` selects an output
  attribute path. The first hop follows matching references. Later hops
  conservatively include all consumers. This shows possible impact,
  including stack outputs. Use a plan to find actual changes.
- A declaration graph is symbolic. It evaluates the Rust program. A
  saved graph uses the recorded document and provider descriptions and
  does not invoke the declaration closure. Add `--plan FILE` to `graph` or
  `explain`, or pass `FILE` to `permissions`, for concrete targets.
- `plan --json` includes reported permission changes on affected resources.
  `access.requires_review` flags grants that cannot be shown to fit the
  previous request. `access.unresolved` means some inputs are still pending.
- `changes[].removals` names every physical generation leaving management,
  including the provider configuration, destination and target. The
  `disposition` is `before_replacement`, `after_deployment` or `retain`.
  Check the first case for downtime. In an account move, the old object
  can belong to a different account from the replacement.
- `verify FILE` displays the saved plan offline. `verify FILE --json`
  includes the same `changes` plus the authorized `operations`. The graph
  covers the desired resources. Review the removal list as well when
  tearing down or replacing infrastructure.

To find the Rust fields that request the Redis publisher credential,
join the binding edges to the source records.

```sh
jq -r '
  .nodes as $nodes
  | .edges[] | select(.to == "events-publisher")
  | .from as $workload | .bindings[] as $field
  | $nodes[$workload].sources[] | select(.binding == $field)
  | [$workload, $field, .file, .line] | @tsv
' graph.json
```

This finds `events.password` in the redirect workload and points to its
[declaration](../examples/links/src/storage.rs). The Redis workload
itself also depends on the credential to configure its users. That edge
has no Rust binding. Include edges with empty `bindings` when drawing the
full graph.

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

Put a trusted Lean file named `spelter.lean` in the project root. For
example, [Notes](../examples/notes/spelter.lean) forbids runtime deletion.

```lean
import Spelter
open Spelter

theorem nobody_deletes_notes :
    ∀ p ∈ stack.principals, ¬ stack.mayDelete p "Notes" := by decide
```

Run `cargo spelter prove --stage demo` with the pinned Lean toolchain.
Pass another trusted file with `cargo spelter prove review.lean --stage demo`.
A failed theorem prints its name and Lean's diagnostic and fails the command.
`cargo spelter permissions --lean` exports the generated stack module.
[Jobs](../examples/jobs/spelter.lean) shows exact sender and receiver lists.

The proof concerns the access the current program asks its providers to
apply, as they report it. It trusts the program, provider disclosure, report
projection and decoding. A provider can under-report. The proof cannot
establish cloud enforcement, network reachability or handler behavior.
Unknown requests print a diagnostic and grant the principal every modeled
action on every target. See the [library](../crates/spelter-engine/proof/README.md)
for supported statements, managed policy assumptions and proof boundaries.

The [Notes emulator test](../examples/notes/tests/emulator.rs)
`deploying_gives_the_function_exactly_what_its_bindings_name` compares the
inline IAM policy with six expected action/resource pairs. The
[Jobs test](../examples/jobs/tests/queue.rs)
`a_queue_binds_both_lambdas_and_owns_its_mapping` checks that the consumer
may receive messages and may not send them. Neither verifies managed policy
contents or general provider fidelity.

Both the Rust project and the selected Lean file can run code. Protect the
policy in CI. This command works without a plan and grants no deployment
approval. Keep the resolved allowlist and approval checks for deployment.

### Inspect a refusal

`verify FILE --policy access.json --json` returns the complete comparison
in `policy_verdict`. The existing `policy` flag says whether a policy was
supplied. Check `policy_verdict.authorized` and the process exit status.
For example, wiring a second database credential into an existing service
and adding a new worker could return this excerpt.

```json
{
  "policy": true,
  "policy_verdict": {
    "format": "spelter.permission-check.v1",
    "authorized": false,
    "stack": [],
    "resources": {
      "Api": [
        {"reason": "secret", "name": "WRITER", "pointer": "/props/token"}
      ],
      "Worker": [{"reason": "missing_resource"}]
    }
  }
}
```

`stack` lists problems with the format, stack, stage, resolution or
exported values. `resources` groups only refusals by logical ID.
A changed binding names the field. A changed provider statement reports
`provider_access`. Compare the two permission files for the exact statements.
Both `verify` and `apply` exit unsuccessfully on denial and print the
same comparison with `--json`. Apply stops before any writes. A successful
`apply --json` still prints the receipt. An unreadable plan or policy
fails before comparison, so there may be no JSON in that case.

The Rust API exposes the same result through
`requested.compare(&allowed)`. Use `requested.check(&allowed)?` if
you only need to enforce the decision.

## What gets pinned

`document --closed` materializes builds and rejects remaining callbacks,
process-local secret values and native actions. Use named secret sources
resolvable by the applying host. For a custom reader, register it on
the host with `Stack::provide_secret::<MySource>()`. When you accept an
external document through `App::review_document`, register every permitted
source explicitly and validate the destinations before review. No ambient
environment fallback is allowed for unregistered inputs on that path.

A reviewer never sees a secret's value, and can tell secrets apart. In a
permission statement, in the plan, the review and `cargo spelter
permissions`, a secret reads as its source's name, `<secret WRITE_TOKEN>`,
and `<secret>` only for a value the program holds. Text joined to a
secret, as `interpolate!("Bearer {}", ...)` joins it, shows in the plan's
grant as `Bearer <secret WRITE_TOKEN>`, and in the permission report
beside the secret's line: `secret "WRITE_TOKEN" → /given/token/allow/0/text
in "Bearer <secret WRITE_TOKEN>"`. A permission statement holding any other
private value, such as a generated attribute of another resource, cannot
be approved, because nothing a reviewer reads would say what it is.

Where a statement or a plan shows `<secret ...>`, a secret is there, and
plain text never reads as one. A plain string that holds a `<`, such as
one that is itself `<secret WRITE_TOKEN>`, is shown whole as
`<text <secret WRITE_TOKEN>>`. Inside text joined to a secret, a plain `<`
is written `<<`. A name that holds anything but letters, digits, `_`, `-`,
`/` and `:` is quoted. So a policy that allows the secret does not allow
the text. A statement approved before this version, with `<secret>` for a
named secret, no longer matches and must be approved again.

Two limits. A policy compares the names of the secrets in a statement, not
the text they are joined to: a change from `Bearer` to `Basic` around the
same secret shows in the plan as a different grant and passes a saved
policy. And what a provider reports as its own access is built from
values in which a secret reads `<secret>`, so a provider that copies a
value into its report shows a secret and the plain text `<secret>` alike
there; the plan's own lines for the value tell them apart.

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

| Question | What must hold | Theorem |
| --- | --- | --- |
| Can this attempt start? | Each requested effect matches an approved effect in every field. The lists contain no duplicates. | `exactAuthorization` |
| Can a retry repeat a confirmed write? | No requested effect appears in the supplied durable confirmations. | `noReplay` |
| Did this attempt finish? | Each effect requested under the lock appears exactly once in the receipt. Order can differ. | `exactCompletion` |
| Can the receipt include work outside the review? | Every recorded effect belongs to the original approval through the locked request. | `composition` |
| Does access fit `--policy`? | Every resource, binding, credential route and import is covered, including routes to stack outputs. | `exactPolicy`, `exactCoverage` |

For example, suppose a plan approves creating a queue and a consumer.
The first attempt checkpoints the queue and stops. A retry can request just
the consumer. A successful receipt for that retry must put the queue in
`previous` and the consumer in both `requested` and `effects`.
The engine supplies the previous confirmations from state. Lean checks
the supplied records and cannot recover a missing checkpoint.

Run `scripts/check proof` to check the [theorem dependencies](../crates/spelter-engine/proof/Checks.lean)
and [Rust agreement tests](../crates/spelter/tests/approval.rs).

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
and the [Cloudflare publisher](cloudflare.md).
