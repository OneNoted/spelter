# Prove a property of a stack

Install the version in [lean-toolchain](lean-toolchain) and put `lean` on
`PATH`. Write `spelter.lean` in the project root. For example, in
[Notes](../../../examples/notes/spelter.lean) you can ask for a complete
list of writers and forbid deletion.

Run `cargo spelter prove --stage demo`. See [review](../../../docs/approvals.md)
for selecting and protecting the policy. Lean accepts arbitrary axioms.

## What to ask

Compare `stack.holders` with the exact intended list. A universal restriction
can pass when a grant or resource is missing. Principals include declared
resources without grants. Check physical aliases as well as logical IDs.
`stack.secretRoutes` and `stack.readersOfSecret` cover explicit inputs only.
Check `stack.report.secretOutputs` separately. Other credentials may give
indirect access. A public Lambda URL permits both reported invoke actions
through the URL for anyone, including callers outside the stack.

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

Within one Allow, action and resource must both match. Case-insensitive
wildcards range over modeled actions. An unmatched pattern or a literal ARN
in a symbolic report is unknown. A prefix can reach some object.
`.resource "Notes"` means the bucket and `.objects "Notes"` its objects.
`.logGroup "ApiLogs"` means the streams of the log group `ApiLogs`, the
one declared with the function `Api`.
Resolved names can include namesakes in other accounts and regions, except
log groups, which are known by partition, account, region and name.
Read includes version reads. Delete is separate from write. Ask `mayDo`
about a specific action. Delivery to Lambda grants no receive permission.

`logs:CreateLogStream` and `logs:PutLogEvents` act on a group's log
streams ([CloudWatch Logs resource types](https://docs.aws.amazon.com/service-authorization/latest/reference/list_amazoncloudwatchlogs.html)),
and a `*` that ends an ARN segment reaches past its colon
([IAM wildcards](https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_policies_elements_resource.html#reference_policies_elements_resource_wildcards)),
so `log-group:NAME/*` reaches every group whose name starts with `NAME/`.
A log action therefore counts only on one group's own streams: a group's
ARN followed by `:*` in a plan's report, or, resolved,
`arn:PARTITION:logs:REGION:ACCOUNT:log-group:NAME:*` in the function's
own partition, account and region. A log action on any other pattern, and
any other action on that pattern, decodes as unknown.

`stack.confined p a (some g)` is true when no grant of `p` for `a` is
unknown or reaches `*`, and every log group such a grant names is `g`: by
its ID, or, resolved, by the ARN of a group the report declares, which
must be `g`. An ARN of a group the report does not declare makes it
false. `stack.confined p a none` is the same with no log group allowed.
`confinedLogs` turns `confined` into a statement about every group. The broad AWS managed logging policy decodes as unknown.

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
  secret name for Secrets Store, or an empty list for AI. Any other kind
  lists each field's name followed by its value, in field-name order:
  `["class_name", "Room", "script_name", "chat"]`. Local resources
  use binding names because the report omits generated IDs. Local service
  links retain their target names. Worker reports omit permissions internal
  to bound services and the account's effective policy. The binding check
  makes no claim about public routes or operations behind a binding.

## What is trusted

Providers can under-report. Neither [Notes](../../../examples/notes/tests/emulator.rs)
nor [Jobs](../../../examples/jobs/tests/queue.rs) establishes general report
fidelity, managed policy contents, enforcement, reachability, out-of-band
grants, physical aliasing or handler behavior.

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


Run `scripts/check proof` for the examples, round trips and [axioms](Checks.lean).
Grant transfer and conservative decoding assume independent decoding of one
subject and request at a time. Allowlist comparison still needs two resolved
reports. A declaration proof never approves a plan.
