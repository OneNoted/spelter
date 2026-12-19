# What Spelter covers of Alchemy

Spelter is its own tool. Alchemy is the closest thing to compare it with,
so this list tracks which of Alchemy's workflows an application can run
with Spelter on supported services. Start with the [workflow comparison](experience.md)
and [local measurements](benchmarks.md). The number of provider packages
is a separate inventory. A workflow counts when the app can run it,
recover from a failure, and produce evidence a person or agent can check.

The target is the behaviour of [Alchemy 2.0.0-beta.88 at 7a86ccea][baseline].
Start with a user program and compare what gets declared, the plan, the
provider calls, the resulting state and the next deploy. Repeat with a
failure between writes. Use Rust traits, structs, handles and async functions
to express those behaviours. Keep the document and provider interfaces open
to change until the corresponding examples work.

This is a working checklist. A checked box covers the scenario described.
A provider name alone says little about which operations and options work.

## First checks

- [x] [Ownership before replacement][replacement]. Check a known target
  while planning and again before applying. For a name resolved during
  deploy, check it before touching the old object. Cover both replacement
  orders, a name taken since planning, and a failed adoption. Check every
  target in a binding cycle before writing the first peer.
- [x] [Adoption overrides][adopt]. An owned object can be recovered. An
  unowned one requires permission. A resource's explicit choice overrides
  the scope, which overrides the deploy flag. Preserve the difference
  between omitted and false in a round trip through the document.
- [x] [Removal policies][policy] and [protection][protect]. Persist changes
  even without provider writes. Show policy changes during review.
  Refuse deletion, destroy and replacement while protected.
  A failed update cannot lift protection. Finishing cleanup of an older
  generation can proceed while the current one is protected.
- [x] [Namespaced bindings][namespaces]. The [Notes tests](../examples/notes/tests/scopes.rs)
  check read and write grants for separate buckets, an explicit shared
  bucket and a root bucket declared before or after its consumers.
- [ ] Deploy both copies and test reads and writes in each scope. Vary the
  declaration order with an explicit binding.
- [x] **Spelter recovery check.** Deploy A, attempt B, then request A again.
  Keep A's original identity, remove B if owned, and get an empty next plan.
  Exercise failure both before B exists and after B has been created.
- [x] **Spelter declaration rule.** Refuse duplicate declarations with
  conflicting removal or adoption policies. This is a local safety decision.
  Accept identical declarations in either order.

The tests live in [engine lifecycle](../crates/spelter-engine/tests/lifecycle.rs),
[crash simulation](../crates/spelter-engine/tests/simulation.rs),
[stack](../crates/spelter/tests/stack.rs),
[functions](../crates/spelter/tests/functions.rs) and
[notes scopes](../examples/notes/tests/scopes.rs). Run these without a cloud account.

```sh
cargo test --locked -p spelter-engine --test lifecycle
cargo test --locked -p spelter-engine --test simulation -- --nocapture
cargo test --locked -p spelter --test stack --test functions
cargo test --locked -p notes --test scopes
```

These checks use Rust providers and local state. The notes scope tests
inspect the real S3 grants without provisioning AWS. The simulation tests
recovery from durable writes in a model. It cannot prove how quickly
a cloud reports a write or whether IAM accepts a policy.

## Implementation checks

### 1. Resource model

- [x] **[Rename][rename].** Move a resource, keep its physical identity and
  update every consumer. Reuse its old ID for a different object in the same
  deploy. Test chains, conflicts, protected resources and interrupted moves.
- [x] **[References](https://alchemy.run/infrastructure-as-code/references/) and
  [outputs](https://alchemy.run/infrastructure-as-code/outputs/).** Consume
  typed outputs across stages and stacks. Read an external object. Destroy
  the consumer and leave the owner untouched.
- [x] **[Actions][actions].** Run a migration at apply time, persist its
  result, skip it on identical inputs, and rerun it on change. Its dependents
  must wait and must stop on failure. Extend this to builds and commands.
- [x] **[Circular bindings][cycles].** Reserve stable identities where the
  provider supports it, wire the peers, then reconcile. Interrupt and resume.
  Accept stable peer attributes in properties and grants. Reject peer
  references to unknown attributes before mutation. Wait for external
  inputs at apply time, then checkpoint all peers together. Stop for a
  new plan if a late input changes an approved peer identity. Replace
  one peer in either order, recover its reserved identity after failure
  and rewire the other peer. When both peers change, hold back the
  downstream consumer until the whole cycle recovers.
- [x] **[Provider contract][providers].** Type aliases, version upgrades,
  stable attributes and local overrides. Linked default providers can clean
  up the last declaration. Explicitly configured providers still need their
  configuration. Reject downgrades.
- [x] [Multiple configurations](../crates/spelter/tests/providers.rs).
  Use the same provider in different destinations, detect aliases that
  point to the same object and keep the original client during cleanup.
  Upgrade state with secret fingerprints intact.
- [x] [Independent provider](../crates/cargo-spelter/tests/provider.rs).
  Generate, compile and test a standalone crate and use it in another app.
  Catch missing effects and discarded credentials with the public suite.
- [x] List managed and unmanaged objects through `App::list`. Verify queue
  enumeration with the AWS emulator. Pass protection through to provider
  planning and apply so a provider can reject a destructive in-place update.
- [x] **[Provider contributions][contributions].** Discover linked CLI
  commands, resource types and state stores. Open only the selected store.
  Enumerate buckets, queues, functions and event source mappings without
  evaluating the stack. Verify the AWS account through a provider command.
- [x] Discover linked authentication checks. Verify the default AWS and
  Kubernetes identities against an emulator and a disposable cluster.
  Test Cloudflare token status with mock HTTP responses.
- [x] [Select a subgraph](../crates/spelter/tests/selection.rs) before builds.
  Include dependencies, refuse conflicting exclusions, and keep omitted
  consumers safe through a [saved apply](../examples/files/tests/cli.rs).
- [x] Filter the public results of `list` by fields and JSON pointers.
  [Search for a bucket by name and tag](../examples/notes/tests/emulator.rs).
- [ ] Combine several providers' dev services in one session. Push
  search filters down to providers where their APIs support it.
- [x] **[Drift](https://alchemy.run/cli/drift/).** Detect missing, modified
  and interrupted resources. Repair from recorded inputs without
  evaluating the program or refreshing outputs. Rewire direct references
  after recreation even if the consumer still exists. Skip actions and
  private generators. A fingerprinted secret, a changed input to a closure
  or an interrupted repair requires a deploy.
- [x] **Spelter ownership check.** [Report a foreign object as Unowned](../crates/spelter/tests/drift.rs)
  and refuse to repair it.
- [x] **[State](https://alchemy.run/state-store/).** Bootstrap a PostgreSQL
  store, exclude a second writer, deploy to another stage and roll back a
  failed migration. Move the same stage between stores via a trusted archive.
  Restore encrypted generated attributes with the right key. Reject a
  missing key, wrong key and damaged ciphertext.
- [x] Keep scoped IDs distinct across restart, transfer and removal. Reject
  invalid rows before journalling. Refuse an unsupported move before
  copying and reject a restore over different state. Ignore unfinished
  temporary files when listing stages.
- [x] Recover one missing peer or a whole stable binding cycle from state.
  Repair changes to Lambda memory, timeout and environment, SQS visibility,
  subscription batch size and the local Worker configuration.
- [ ] Test drift across the remaining provider fields. Cycles that require
  late outputs from their own members need provider support for a separate
  creation and wiring step.

See [renames](../crates/spelter-engine/tests/rename.rs),
[references](../crates/spelter/tests/references.rs),
[actions and builds](../crates/spelter/tests/actions.rs),
[cycles](../crates/spelter-engine/tests/cycles.rs),
[provider changes](../crates/spelter/tests/providers.rs),
[contributions](../crates/spelter/src/contributions.rs),
[drift](../crates/spelter/tests/drift.rs), [archives](../crates/spelter/tests/archive.rs),
[encrypted attributes](../crates/spelter/tests/encrypted.rs) and
[shared state](../crates/spelter-postgres/tests/shared.rs).

```sh
cargo test --locked -p spelter-engine --test rename --test cycles
cargo test --locked -p spelter --test references --test actions --test providers --test drift
cargo test --locked -p spelter --test archive --test encrypted
scripts/check postgres
```

### 2. Prove a whole AWS application

- [x] **[Local development](https://alchemy.run/environments/local-development/).**
  [Start the notes API](../scripts/aws-local) with a loopback emulator,
  wait for readiness and restart on Rust source changes. Check an unauthorized
  and authorized write and read the note after restarting.
- [x] The [AWS dev service](../crates/spelter-aws/src/emulator.rs) starts
  and stops a private emulator. With `dev -- COMMAND`, pass SDK settings,
  the stage and a private state directory to tests or other commands.
  With `dev Api`, serve a named Rust function through the
  [local HTTP bridge](../crates/spelter-aws/src/lambda/testing/http.rs).
  Run the [same HTTP checks](../scripts/notes-check) on an isolated local
  stage with `scripts/aws-local --stage preview_42 --check`.
- [x] [Serve a stack](../crates/spelter-aws/src/lambda/testing/session.rs)
  with one Rust process per function. Route synchronous [Lambda calls][invoke]
  by ARN. Forward binary HTTP requests and responses. Report readiness,
  init errors, timeouts and tagged logs. Check for remote resources while
  holding the stage lock. Use the same deployment for handler discovery.
- [x] Run the [same HTTP checks](../scripts/notes-check) against a live
  Notes function URL in `eu-north-1`, on 13 December 2026, before
  functions had an alias or a log group resource. Verify binary readback, rotate the
  Parameter Store secret and confirm the old token receives HTTP 401.
  Check for an empty next plan and no drift, then verify resource deletion
  through the AWS APIs.
- [x] Mix local and remote resources, switch providers and remember each
  generation's provider through failed replacement and cleanup.
- [x] **[Bindings](https://alchemy.run/infrastructure-as-effects/binding/) and
  [runtime](https://alchemy.run/infrastructure-as-effects/runtime/).**
  [Jobs](../examples/jobs/tests/queue.rs) creates a queue, three functions
  and an event source mapping. Check the [publisher grant](../examples/jobs/tests/calls.rs).
  Send jobs from the HTTP handler through the publisher to SQS. A local
  poller invokes the consumer and acknowledges successful receipts.
  Match message IDs with handler logs, verify the failed job's second
  attempt and check visible and in-flight counts. Separately send a mixed
  batch and verify [partial batch responses][batches].
- [x] [Check current and versioned S3 reads separately](../examples/notes/tests/scopes.rs).
  Inspect the generated grants and [read two versions](../examples/notes/tests/emulator.rs)
  against the emulator, including a historical read after deletion.
- [x] [Typed RPC](../crates/spelter-aws/tests/ui/invoke_signature.rs) rejects
  mismatched arguments and results. [Swap the HTTP handler's destination](../examples/jobs/tests/calls.rs)
  between Lambda and SQS. Check both plans, the input and output grants of
  a queue pipe, and partial retries for malformed JSON or a failed sink.
- [x] Connect S3 and SQS clients to a deployment with the caller's credentials.
  Read and write binary data, reject an incompatible resource kind and trace
  a directly submitted message through the local consumer.
- [x] [Release builds](../scripts/verify-aws) on Linux x86-64. Compare the
  uploaded bytes and inline IAM grants with the expected values, run the
  packaged binaries locally, rotate the Notes token, check the next plan
  and drift, destroy and verify absence through the emulator APIs.
- [x] [Live Jobs deployment](../scripts/verify-aws) in `eu-north-1`, on
  13 December 2026, before aliases. Invoke
  the private Submit function and match the SQS message IDs returned by
  Publish to the Consume logs in CloudWatch. The first job succeeded on
  its first delivery. AWS redelivered the failed job with the same ID
  after the queue's 180-second visibility timeout. It succeeded on attempt two.
- [ ] Trace calls across functions and extend event sources and sinks
  beyond the queue example.
- [x] [AWS emulator](../examples/notes/tests/emulator.rs). Exercise the
  notes runtime and secret rotation. Enable S3 versioning, repair a suspended
  bucket and delete all versions and delete markers when force destroy is set.
- [x] Deploy new execution roles on AWS, compare the action and resource
  pairs in the inline policies with each handler's declared permissions,
  and exercise the handlers under those roles (13 December 2026, before
  each function had its own logging statement).
- [ ] **[AWS](https://alchemy.run/aws/).** Test that AWS denies operations
  outside each role's grants. Expand S3 and Lambda options,
  including notifications, aliases and networking. Track IAM,
  messaging, storage, compute, networking, DNS and observability separately.
- [x] **[CLI](https://alchemy.run/cli/).** [Exercise](../examples/files/tests/cli.rs)
  the `live_$USER` default, stage overrides, `--env-file`, JSON plans and
  drift, exit codes, repair, state export and import. Select an existing
  AWS profile. Forget an unprotected leaf in state. Migrate a stage
  between local files and PostgreSQL and verify the copy before removal.
- [x] Find one [application entry point](../crates/cargo-spelter/tests/entry.rs)
  with `cargo spelter`. Select resources in Rust, keep unused declarations out
  of the graph and compile the Cloudflare stack independently of the Wasm app.
- [x] **[Test harness](https://alchemy.run/testing/test-harness/).**
  [Reuse a shared test stage](../crates/spelter/tests/testing.rs) and run
  isolated copies concurrently. Check teardown after failure and panic.
  Support local defaults with explicit remote overrides. Use `dev_$USER`
  for `--local` and `test_$USER` for the harness.
- [x] [Check local tools](../crates/cargo-spelter/tests/entry.rs) before
  compiling the stack. Discover commands and flags and distinguish a
  failed plan from one with changes with `plan --check --json`.
- [x] List AWS profiles and Kubernetes contexts. Exercise the
  [native login commands](../scripts/test_auth.py) for AWS SSO and
  scoped Wrangler access with stand-in tools.
- [x] Fetch recent application logs and follow a tail. Check the
  [shared reader](../crates/spelter/tests/logs.rs), CloudWatch in AWS
  Emulator, pod logs on kind, and Workers Logs against a simulated API.
- [ ] Check sign-in and log delivery on live accounts. Add shared profile
  management, external secret sources, and hosted CI previews.

Run `scripts/check aws` and `scripts/check lambda` with AWS Emulator installed.
The [live check](../scripts/verify-aws) requires an explicit profile and region,
creates billable resources and exposes a public Notes URL. See the
[setup and cleanup instructions](aws.md#deploy-to-a-dedicated-account).

### 3. Repeat on Cloudflare, then expand coverage

- [x] Run [two Rust Workers](../examples/edge) with Wrangler. Verify a
  service call, KV persistence, a queue receipt and unchanged gateway
  configuration on a second `dev --prepare` with [the local test](../scripts/edge-local).
  Repair a modified configuration
  and a deleted one. The provider manages local
  configuration. Wrangler supplies the KV and queue bindings.
- [ ] Run a second Edge Notes plan and check that it has no changes.
- [x] Deploy [Sharing](https://github.com/notes-supply/sharing-is-caring/blob/main/spelter.rs) on Cloudflare with pinned Worker
  modules, static assets, limits, a public text binding and an exact custom
  domain. Check HTTPS responses, public assets and both deployed modules
  with `scripts/verify-worker` and Sharing’s `scripts/verify.py --previews`. Exercise update,
  rollback, no-op deploy and deletion on an unrouted stage. Domain deletion
  is covered by a simulated API, with the production hostname left attached.
- [x] [Build a Rust Worker](../crates/spelter-cloudflare/src/remote/build.rs)
  from the app during planning. Share the build across modules and assets.
  [Check](../crates/spelter-cloudflare/src/remote/tests.rs) that a move between
  checkouts with identical bytes produces no writes and a code edit plans an update.
- [x] Declare Workers in the stack with [handlers checked by the compiler](../crates/spelter-cloudflare/tests/ui)
  and compare the bindings recorded in the final Wasm with the native
  declaration. Build the browser Wasm without a shell script.
- [x] Follow typed service references from a local root. Run separate
  builds for the gateway and API, consume a typed queue and use
  `dev -- COMMAND` to exercise the handler over HTTP.
- [x] [Keep the same local listener](../scripts/test_worker_reload.py)
  across a Rust edit, rejected build, fixture change, and correction.
  Check HTTP responses and retained KV contents throughout.
- [x] Generate a [Workers AI project](workers-ai.md). Exercise routing,
  chat, streamed bytes, embeddings, AI Search queries and indexing status,
  and a Vectorize index with
  [local fixtures](../scripts/test_worker_ai.py). Run the release modules
  through `workerd` with [local HTTP and RPC services](../crates/spelter-cloudflare/tests/fixtures/models.mjs).
  Check upload metadata against Wrangler's dry run and opt-in public stage
  URLs against a simulated API.
- [x] Use the [shared Lean check](../crates/spelter-cloudflare/src/remote/website.rs)
  to reject unapproved AI, search instance, index, log and preview access separately.
- [ ] Check real model and index responses, public stage URLs, and
  persisted logs on a disposable Cloudflare account.
- [x] Decide production Worker updates with an [executable Lean 4 policy](../crates/spelter-cloudflare/proof).
  Prove exact public binding names and kinds, the allowed write, the
  absence of cleanup and the match between a proposed upload and the
  approved plan. Check with `scripts/check proof`.
- [x] Extend [authorization checks](approvals.md) to the shared engine.
  Check sealed inputs, targets, provider access, secret routes, imports,
  approved operations and completion records. Retry after interruptions
  and refuse a larger change. Exercise the CLI on Files, Notes, Jobs and Links.
- [ ] Verify the projection from Rust, the executor and the provider effects.
  These remain trusted.
- [x] Check [state writes and lock ownership](../state-worker/index.test.js)
  against in-memory SQLite.
- [ ] Verify a migration from disk to D1 by comparing archives, plans and
  drift. The [concurrent writer and stale lock tests](../crates/spelter-cloudflare/src/remote/d1/mod.rs)
  require a live account and are skipped by the local suite.
- [x] Separate the [publisher](../crates/spelter-cloudflare/src/remote/website/release.rs)
  from the build. Reject an incorrect account or domain, altered bytes,
  a new grant, a creation and changes outside the approved plan.
- [ ] Provision remote KV namespaces, queues and service bindings. Check
  permissions, real service calls, delivery and cleanup against Cloudflare.
- [x] Index the 48 pinned [packages][packages] by direct declarations,
  exports and test files. See the [reproducible inventory](provider-inventory.md).
- [ ] Review indirect factories and map individual operations, bindings
  and tests to Rust. Cover other clouds, websites, containers,
  databases, GitHub, SaaS and workload identity. Track [Domain](https://alchemy.run/domain/),
  [AI](https://alchemy.run/ai/), [Cluster](https://alchemy.run/cluster/),
  durable actors and workflows as separate public APIs.

### 4. Kubernetes

These checks use the [current Kubernetes surface](https://alchemy.run/kubernetes/)
as a reference and exercise [Links](../examples/links/README.md) on kind.
Run `scripts/check kubernetes`. This is separate from the pinned inventory.

- [x] [Use selected kubeconfig contexts](kubernetes.md), disposable clusters,
  namespace ownership, generated service accounts, scoped ConfigMap RBAC,
  Services, Ingress, Deployments, Jobs and CronJobs.
- [x] [Reconcile against a real API](../crates/spelter-kubernetes/tests/cluster.rs).
  Exercise dry runs, server-side apply conflicts, readiness, rollout failure,
  drift, correction, replacement and deletion preconditions. Install a
  rendered Helm chart and a custom resource with its CRD.
- [x] Build Rust executables, load verified images into kind and publish
  to a [temporary TLS registry](../crates/spelter-kubernetes/tests/registry.rs).
  Run the app through a port forward and [reload after a failed build](../scripts/test_links_reload.py).
- [x] [Interrupt and resume a reviewed deployment](../scripts/test_kubernetes.py),
  inspect mounted keys and verify requests, delivery retries, SQL privileges
  and Redis ACLs. Exercise a separate ConfigMap publisher with restricted RBAC.
- [ ] Run on a managed cluster with registry pulls and a real ingress controller.
  Extend chart handling to hooks and test more custom controllers. Track
  network policies and persistent storage as separate lifecycle cases.

[baseline]: https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc
[replacement]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/test/apply.test.ts#L10712-L10859
[adopt]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/src/AdoptPolicy.ts#L6-L33
[policy]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/src/RemovalPolicy.ts
[protect]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/test/apply.test.ts#L3371-L3594
[namespaces]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/test/apply.test.ts#L882-L908
[rename]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/test/apply.test.ts#L8486-L8622
[actions]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/test/apply.test.ts#L196-L260
[cycles]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/test/apply.test.ts#L2242-L2310
[providers]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/src/Provider.ts
[contributions]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy/src/Contributions.ts
[packages]: https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages
[invoke]: https://github.com/alchemy-run/alchemy/blob/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/aws/src/Lambda/InvokeFunctionHttp.ts
[batches]: https://docs.aws.amazon.com/lambda/latest/dg/services-sqs-errorhandling.html
