# Prove a property of a stack

Install the version in [lean-toolchain](lean-toolchain) and put `lean` on
`PATH`. Write `spelter.lean` in the project root. For example, in
[Notes](../../../examples/notes/spelter.lean) you can ask for a complete
list of writers and forbid deletion, and in
[Edge](../../../examples/edge/spelter.lean) for the only Workers that are
public, run on a schedule or hold the data.

Run `cargo spelter prove --stage demo`. See [review](../../../docs/approvals.md)
for selecting and protecting the policy. Lean accepts arbitrary axioms.

## What to ask

- Compare `stack.holders` with the exact intended list. A universal
  restriction can pass when a grant or resource is missing. Principals
  include declared resources without grants.
- An object the program looks up under two IDs is one object to every question
  (`lookupsAlike`), unless both names are literal and differ. A declared AWS
  object that is also looked up, and one that another stack reaches, are for
  you to check.
- `stack.secretRoutes` and `stack.readersOfSecret` cover explicit inputs
  only. Check `stack.report.secretOutputs` separately; other credentials may
  give indirect access.
- A public Lambda URL lets anyone, including callers outside the stack, use
  both reported invoke actions through the URL.
- A proof speaks of what the program declares. What somebody adds by hand,
  such as a policy on a role, is for `drift`.

## Meaning of a grant

[Report.lean](Report.lean) decodes requests into the typed actions, targets
and statements in [Grants.lean](Grants.lean). A decode error grants the
principal every action on every target and prints the ID, field or
`additional`, and the reason: missing disclosure, unknown actions or
managed policies, unsupported resource patterns or expressions,
conditions, denies or unrecognized provider additions. Unknown additions
may also expose the principal's URL. An empty object discloses no extra
grants. A proof that does not depend on the unknown permission can still
pass.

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
* Use `.bind` and `.worker "DB" "d1" ["database-id"]` for the bindings of
  a `WorkerScript`. Remote targets are the reported identifiers, including a store ID and
  secret name for Secrets Store, or an empty list for AI. Any other kind
  lists each field's name followed by its value, in field-name order:
  `["class_name", "Room", "script_name", "chat"]`. Local resources
  use binding names because the report omits generated IDs. Local service
  links retain their target names. Worker reports omit permissions internal
  to bound services and the account's effective policy. The binding check
  makes no claim about public routes or operations behind a binding. Such
  a binding also counts in `stack.binders` for every resource of its kind,
  since its identifier is not known to name a declared one.

### Cloudflare Workers

Name a target by the ID the program gives it: `.d1 "History"`, `.kv`,
`.r2`, `.queue`, `.hyperdrive`, `.vectorize`, `.search`, `.secret
"StripeKey"`, `.certificate "Origin"` for a client certificate,
`.privateService "Wiki"` for an HTTP service on a private network,
`.flags "Flags"` for every flag of an app, `.ai`,
`.browser`, `.images`, `.loader` and `.media` for the bindings that name no
resource, `.service "Api"` for the HTTP handler of the Worker `Api`, and
`.calls "Api" "Notebook"`, `.durable "Api" "Visits"` or
`.workflow "Api" "Publish"` for an entrypoint it answers or a class or
workflow it hosts. A binding to the entrypoint `default` reaches the HTTP
handler. `.awsRole "ApiRole"` is the role `Api` takes in AWS. The policies of
the role count as the Worker's own, so ask as you would of a function:
`stack.mayWrite "Api" "Photos"`. They are read from what is written to AWS,
never from what the Worker says. A Worker that may take a role may do
anything, unless everything about that role is understood
(`roleUnderstood`): the binding names the role, the role trusts this Worker,
and every policy that may belong to it was read. A policy whose role is not
understood may belong to any. Otherwise the Worker may do all that the
policies allow (`roleComplete`). From [Edge](../../../examples/edge/spelter.lean):

```lean
theorem only_the_gateway_calls_the_api : stack.binders (.service "Api") = ["Gateway"] := by decide
```

`.d1 "History"` names a declaration. A resource the program looks up may
be a declared one of its family, unless both names are literal strings
and differ. A binding to it then also counts for each declared one it may
be. Secrets Store secrets and managed secrets are one family, and an
account has one Secrets Store, so a secret's store tells none apart. Workers
and WorkerScripts are one family, and so are client certificates. A deploy
refuses two declared resources that would own one object. Check physical
aliases outside the program as well: a binding by literal ID or another
stack can reach the same database.

A target or queue that names nothing in the report proves nothing: every
principal may bind or consume it, and `stack.bound` is `none` for a
principal that is not declared. `.calls`, `.durable` and `.workflow` name
nothing unless their Worker discloses that it exports that entrypoint,
class or workflow. A WorkerScript discloses none, so every such name on
one names nothing.

* `stack.binders t` lists every Worker that may bind `t`. The Worker that
  exports a class, workflow or entrypoint counts. A binding by literal ID
  counts for every resource of its kind. `.service "Api"` asks who reaches
  the HTTP handler only, and `.calls "Api" "Notebook"` who makes the calls
  of one entrypoint.
* `stack.callers "Api"` lists every Worker that may reach `Api` in any
  form: its HTTP handler, an entrypoint, or a class or workflow it hosts.
* `stack.watchers "Api"` lists every Worker that may be handed the events of
  `Api`. A watcher sees the logs of the Worker it watches, and the URL and
  headers of its requests, all of them when it asks, but no body. A secret
  in one of these reaches it, and `stack.readersOfSecret` does not follow
  that. Code that a
  Worker with `.loader` runs gets only what the Worker gives it, which the
  report cannot see.
* `stack.bindsExactly "Gateway" [...]` holds when the Worker may bind those
  targets and no others, in any order. It is false when a grant of the
  Worker is unknown or names a literal ID, and for a resolved report.
* `stack.consumers "Changes"` lists the Workers the queue may deliver to,
  and those its failed messages reach through any number of dead-letter
  queues. A consumer whose queue, Worker or dead-letter queue is not
  declared makes every principal a consumer.
* `stack.scheduled` lists the Workers that run on a cron, and any resource
  whose additions are not understood. It does not count an alarm a
  Durable Object sets or a Workflow that sleeps.
* `stack.public` lists the Workers with a `workers.dev` URL, a
  `Worker.Domain` or a `CustomDomain`.
* `stack.published` pairs each tunnel ingress with a hostname it publishes.
  A rule without a literal hostname, and a catch-all that does not answer
  `http_status:` and a code, publish every hostname pointed at the tunnel,
  listed as `*`.
* `stack.online` pairs each Worker with a class it hosts whose containers
  may reach the internet. It is `none` when a class has a container and no
  application in the report says so. A container holds no binding and no
  secret of its own: its Worker hands it both in code, which the report
  cannot see, so what a Worker may bind or read, count its containers in.
* `stack.readersOfSecret "EDGE_WRITE_TOKEN"` is `some` list without
  repeats of the resources given the secret, the Workers that may bind
  what keeps it, and the Cloudflare services its scopes name, such as
  `"ai_gateway"`. What keeps a secret is a `SecretsStore.ManagedSecret`
  holding it, a `Hyperdrive.Config`, whose Workers act on its database with
  it as the password, or a client certificate, whose Workers act with it as
  the private key. A Secrets Store binding by literal store or name counts
  for every secret. It is `none` when no resource is given the secret, or
  when something that keeps it is not understood, a scope that is not
  understood included. A value passed on through a service, queue,
  Durable Object, response or log is not followed.

A binding, event or field that is not understood decodes as unknown, and
so does a reference to a resource of another kind than its field expects.
A field that gives no reach, such as a domain's zone, may hold any value.
An addition on any Cloudflare resource that is not understood might route
the public to any Worker: every Worker is then public, and
`stack.published` and `stack.online` are `none`. A `--local` report discloses no Cloudflare
additions, so it leaves every Cloudflare resource unknown.

## What is trusted

Providers can under-report. Neither [Notes](../../../examples/notes/tests/emulator.rs)
nor [Jobs](../../../examples/jobs/tests/queue.rs) establishes general report
fidelity, managed policy contents, enforcement, reachability, out-of-band
grants, physical aliasing or handler behavior.

`permissions --lean` emits the generated Spelter module: Rust quotes the
projection used for allowlist comparison as a single string literal. The
pinned Lean process starts in a fresh directory with a cleared environment,
the bundled modules, the generated module and the selected policy. The
trusted `permissions%` elaborator parses the JSON and quotes concrete
constructors, so no provider data is read as Lean source. The projection,
decoder and quotation are part of the trusted input path. The kernel checks
`by decide` over the resulting stack; the examples need only ordinary
`decide` and no Mathlib. For larger reports, splitting goals or raising
heartbeats keeps that boundary. `native_decide` also trusts compiled
evaluation and adds an axiom.

Run `scripts/check proof` for the examples, round trips and [axioms](Checks.lean).
Grant transfer assumes that each subject and request decodes alone. The
resolution after decoding reads the whole report, and a report that grows
only lets it allow more. Allowlist comparison still needs two resolved
reports. A declaration proof never approves a plan.
