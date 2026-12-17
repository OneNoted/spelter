# Prove a property of a stack

Install the version in [lean-toolchain](lean-toolchain) and put `lean` on
`PATH`. Write `spelter.lean` in the project root. For example, in
[Notes](../../../examples/notes/spelter.lean) you can ask for a complete
list of writers and forbid deletion.

```lean
import Spelter
open Spelter

theorem writers :
    stack.principals.filter (stack.mayWrite · "Notes") = ["Api"] := by decide

theorem nobody_deletes_notes :
    ∀ p ∈ stack.principals, ¬ stack.mayDelete p "Notes" := by decide
```

Run `cargo spelter prove --stage demo`. Supply a different trusted file with
`cargo spelter prove review.lean --stage demo`. The command evaluates the
current declaration without planning or deploying. A failed proof exits
unsuccessfully and prints the source position, theorem name and Lean diagnostic.
Review the Rust program and the policy before running them. Both can run code.
Protect the policy independently in CI. Lean also accepts arbitrary axioms.

## What to ask

* `stack.report` is the [approval checker's](Approval.lean) lossless policy
  projection. Each subject has a logical ID, kind, lookup flag, provider
  identity, version, destination, target and additional access. Each binding
  retains its field and canonical JSON. Import identities are canonical JSON
  in `Route.name`. Secret routes record names and JSON pointers. Output
  routes are separate.
* `stack.principals` lists all declared resource IDs in report order, including
  resources without grants. `stack.mayDo "Api" .getObject (.objects "Notes")`
  asks whether the principal may perform that action. `stack.holders` lists
  every declared principal that may do so. Use equality with a list to require
  an intended grant as well as exclude extra recipients. A universal restriction
  alone could pass when the resource or grant is missing.
* `stack.secretRoutes` gives (name, resource, pointer) triples.
  `stack.readersOfSecret "NOTES_WRITE_TOKEN"` gives the receiving resources.
  Both describe explicit input routes. Check `stack.report.secretOutputs`
  separately. Neither query infers reads through other credentials.
* `stack.public` lists Lambda URLs and possible exposure from unknown provider
  additions. A URL permits both reported invoke actions via the URL for
  **any** caller, including IDs outside the stack.

## Meaning of a grant

[Report.lean](Report.lean) decodes requests into the typed actions, targets
and statements in [Grants.lean](Grants.lean). A decode error grants every
action on every target to the principal and prints the ID, field or
`additional`, and reason. This includes missing disclosure, unknown actions
or managed policies, unsupported resource patterns or expressions, conditions,
denies and unrecognized provider additions. Unknown additions may also expose
the principal's URL. An empty object explicitly discloses no extra grants.
A proof can still pass if it does not depend on the unknown permission.

### AWS

The action table cites the AWS Service Authorization Reference per service.
An Allow matches one action and one resource in the same statement. Actions
ignore case and support `*` anywhere, expanded over the table. A pattern
matching no modeled action is unknown. A resource can be `*`, a reference
to an `arn` attribute or a concatenation of that reference and a literal
object path, including `/*`. A path prefix may reach **some** object.
`.resource "Notes"` means the bucket itself. `.objects "Notes"` means
objects in that bucket. A literal ARN in a symbolic declaration is unknown.
For resolved reports the emitted S3, SQS and Lambda ARNs match physical
names and kinds, conservatively including namesakes across accounts and regions.

| Query | S3 bucket | SQS queue | Lambda |
| --- | --- | --- | --- |
| `mayRead` | GetObject or GetObjectVersion | ReceiveMessage or GetQueueAttributes | GetParameter on its secrets |
| `mayWrite` | PutObject | SendMessage | use `.invokeFunction` |
| `mayDelete` | DeleteObject | DeleteMessage | outside the table |
| `mayList` | ListBucket | outside the table | outside the table |

Write means storing data. Delete is separate, even though AWS classifies
deletion as a write. Use `mayDo` for individual actions. The event-source
grant has action `.deliver` with target `.delivery "Jobs" "Consume"`
(logical IDs on declarations, the two ARNs on saved plans). The mapping
does not by itself grant a role permission to receive messages.

A Lambda function's logging statement is CreateLogStream and PutLogEvents
on its own log group, `.logGroup "Api"`; the provider creates the group, so
no function may create one. `stack.confined p a` checks that no grant lets
`p` do `a` to another log group, and `confinedLogs` proves that this is
what it means. A report that still names the managed
`AWSLambdaBasicExecutionRole`, which allows every log group, is not
decoded and so may do anything. The provider's Parameter Store read
targets `.parameter "Api"`, the function's own secrets parameter.

### Kubernetes and Cloudflare

* Ask `stack.mayDo "Role" (.verb "get") (.api "" "secrets" "db")` about
  rules on a role, including wildcard verbs, groups and resources and
  optional resource names. Declarations use `Kubernetes.Object` and omit
  the object's own API kind, name and namespace needed to join RoleBindings
  to roles and workloads. RoleBindings and aggregation are unknown. No
  inference of effective service-account access is made.
* Use `.mountSecret` or `.mountConfig` and `.key "db" "password"` for
  typed bindings, environment sources and direct Secret or ConfigMap volumes.
  Count the entire volume even if no container mounts it. Projected volumes
  are unknown. Service discovery by itself gives no API or key permission.
* Use `.bind` and `.worker "DB" "d1" ["database-id"]` for Worker bindings.
  Remote targets are the reported identifiers, including a store ID and
  secret name for Secrets Store, or an empty list for AI. Local resources
  use binding names because the report omits generated IDs. Local service
  links retain their target names. Worker reports omit permissions internal
  to bound services and the account's effective policy. The binding check
  makes no claim about public routes or operations behind a binding.

## What is trusted

The propositions concern access the program asks providers to apply, as
reported by those providers. An under-reporting provider is trusted. The
proofs do not establish cloud enforcement, network reachability, behavior
inside a handler, out-of-band grants, or physical aliasing of logical IDs.
The [Notes emulator test](../../../examples/notes/tests/emulator.rs)
`deploying_gives_the_function_exactly_what_its_bindings_name` reads back
the four expected inline IAM action/resource pairs. The
[Jobs test](../../../examples/jobs/tests/queue.rs)
`a_queue_binds_both_lambdas_and_owns_its_mapping` checks for ReceiveMessage
and the absence of SendMessage in the consumer policy. Neither establishes
general report fidelity, managed policy contents, RBAC enforcement or
Worker capabilities.

`permissions --lean` emits the generated Spelter module. Rust quotes the
same projection used for allowlist comparison as a single string literal.
The pinned Lean process starts in a fresh directory with a cleared environment
and just the bundled modules, the generated module and the selected policy.
The trusted `permissions%` elaborator parses JSON and quotes concrete
constructors. No provider data is interpreted as Lean source. The projection,
decoder and quotation are part of the trusted input path. The kernel checks
`by decide` over the resulting stack. Both examples work with ordinary
`decide` and no Mathlib. For larger reports, splitting goals or increasing
heartbeats retains that boundary. `native_decide` additionally trusts compiled
evaluation and adds an axiom.

Run `scripts/check proof` from the repository root to check the examples,
round trips, regressions and [axioms](Checks.lean). `addingGrant` proves
monotonicity, `unknownAllows` covers failed decodes, and `permitsMayDo`
transfers both direct and physical grants through the existing allowlist
relation. The latter two quantify over every decoder operating on one subject
and one request at a time, including the bundled decoder. The allowlist
still requires two resolved reports. A declaration proof never approves a plan.
