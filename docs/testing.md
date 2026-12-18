# Checking Spelter

Run `scripts/check core` with Python 3 and Rust. It checks formatting,
Clippy, rustdoc, the workspace tests, a separate generated provider
crate, [native sign-in handoffs](../scripts/test_auth.py) with stand-in
tools, and the dependencies of each runtime build.
Service tests are marked ignored in a regular Cargo run. Run
[`scripts/check`](../scripts/check) for the full suite. [CI](../.github/workflows/check.yml)
runs the same suites separately. All service checks use isolated local services.
The [live AWS check](aws.md#deploy-to-a-dedicated-account) is opt-in.

On Unix, Ctrl-C or SIGTERM gives the service checks time to remove their
private resources. The [cancellation test](../scripts/test_cancellation.py)
interrupts the Kubernetes suite with stand-in tools. A forced kill can
still leave a cluster. Use `kind get clusters` with the same container
runtime and check the exact name in the log before removing anything.

| Command | Requirements and checks |
| --- | --- |
| `scripts/check postgres` | `initdb` and `pg_ctl` on PATH or in `PG_BIN`. Starts a temporary server on a private Unix socket for locking, rollback and CLI migration. |
| `scripts/check aws` | AWS Emulator on PATH or at `AWS_EMULATOR_BIN`. Exercises Notes and Jobs, including the HTTP listener, S3, SQS and Lambda calls. |
| `scripts/check lambda` | Lean, AWS Emulator, AWS CLI v2 and Cargo Lambda or cargo-zigbuild with Zig. Checks uploaded release packages, grants, updates, drift and teardown. On Linux x86-64 it runs both packaged binaries against the local runtime. |
| `scripts/check proof` | Lean 4.35.0 on PATH or installed with elan. Checks the [lifecycle proof and simulation replay](../crates/spelter-core/proof), the [shared approval proof](../crates/spelter-engine/proof), the [production policy](../crates/spelter-cloudflare/proof), theorem dependencies, refusals and publisher against a simulated API. |
| `scripts/check kubernetes` | Linux x86-64, Docker or rootless Podman, kind, kubectl, Helm, skopeo, OpenSSL, curl, Lean and the Rust musl target. Runs real clusters, an independent generated app, a private TLS registry, a restricted publisher, Links, recovery, cleanup and reload. |
| `scripts/check edge` | Node.js 24, npm, Wrangler, `workerd`, and the Wasm target. CI installs `npm install --global wrangler@4.156.0 workerd@1.20261023.1`. The module build uses the wasm-bindgen library; no CLI is needed. Checks typed bindings, GitHub identity, conditional SQL, KV, queues, reload, drift, and a generated AI application. Compares Worker upload metadata for every binding kind and persisted logs with Wrangler's dry run. |

The simulation prints a seed when it fails. Run one case again with
`SIM_SEED=<seed> cargo test -p spelter-engine --test simulation`.
The [mixed walks](foundation.md#the-engine-killed-at-every-point) keep
the original regional seeds and also exercise removal, renames and partial
returns. The proof suite clears `SIM_SEED` to replay the entire simulation.

The compile-fail tests compare compiler output word for word, so a compiler
upgrade can change them. Regenerate with `TRYBUILD=overwrite` and read the
diff.

`spelter_aws::lambda::testing::LocalLambda` is a small stand-in for the Lambda
runtime interface. A test can start your program as Lambda would and send it
events or HTTP requests. For several handlers, start a
[`LocalStack`](../crates/spelter-aws/src/lambda/testing/session.rs) inside
`dev -- COMMAND`. Use `function(id)` to invoke a handler and `logs()` to
subscribe to tagged stdout and stderr. The [queue test](../examples/jobs/tests/queue.rs)
follows both attempts of one job.

## Evidence and limits

The [Alchemy parity checklist](./parity.md) links the Rust tests
to the upstream behaviours they cover and tracks the remaining work.

| Works | How it was checked |
| --- | --- |
| Plans, dependency order, replacement, recovery, adoption, removal policies, stages, sealed secrets, retries and locking | [Lifecycle tests](../crates/spelter-engine/tests/lifecycle.rs) driven by documents against an in-memory cloud |
| Retry and rollback after interrupted deployments | [Simulation](../crates/spelter-engine/tests/simulation.rs) across engine, cloud and user-selected names, including stalls and lost replies |
| Typed props, outputs, secrets, resources as types, scoped bindings and services | [Stacks](../crates/spelter/tests/stack.rs), [functions](../crates/spelter/tests/functions.rs) and [notes scopes](../examples/notes/tests/scopes.rs) |
| Compiled contracts and runtime wiring | [Two-target builds](../scripts/test_links_reload.py) reject swapped nested Redis clients and key references. [Runtime tests](../crates/spelter/tests/wiring.rs) check extra and missing fields and private errors. |
| The compile-time guarantees above | [Core](../crates/spelter/tests/ui) and [AWS](../crates/spelter-aws/tests/ui) programs that must fail to compile |
| S3 and Lambda lifecycles, execution roles, function URLs and Parameter Store | [Emulator tests](../examples/notes/tests/emulator.rs) exercise loss of ownership, secret rotation and cold starts. The [live deployment script](../scripts/verify-aws) targets `eu-north-1` |
| Deployed Notes API | [HTTP checks](../scripts/notes-check) verified binary readback, rejected unauthorized writes and confirmed the previous token stopped working after rotation, on AWS on 13 December 2026, before aliases and log group resources |
| Lambda calls, SQS subscriptions and partial retries | [Local Jobs tests](../examples/jobs/tests/queue.rs) check mixed batches and queue drain. The [live AWS check](../scripts/verify-aws) of 13 December 2026, before aliases, matched both message IDs in CloudWatch and saw the failed job succeed on its second delivery |
| Workers, service bindings, KV and queue delivery | [Two Rust Workers](../examples/edge) running together in local Wrangler |
| Workers AI, AI Search and Vectorize | [A generated project](../scripts/test_worker_ai.py) checks dev fixtures and two production builds. [Triage](../crates/spelter-cloudflare/tests/fixtures/release.mjs) and [the other clients](../crates/spelter-cloudflare/tests/fixtures/models.mjs) run in `workerd` with its AI and Vectorize bindings. Local services answer the HTTP and AI Search RPC calls. |
| Log history and tail | [Reader tests](../crates/spelter/tests/logs.rs), an AWS emulator, [pod logs on kind](../scripts/test_kubernetes.py), and a simulated Workers Logs API |
| Partial deployment | [Dependency checks](../crates/spelter/tests/selection.rs), [CLI checks](../examples/files/tests/cli.rs) and [a Kubernetes update](../scripts/test_kubernetes.py). A denied policy leaves the ConfigMap revision unchanged. The allowed retry verifies the receipt for the single approved change. |
| Deployed Rust Worker, static assets and custom domain | [Sharing](https://github.com/notes-supply/sharing-is-caring/blob/main/spelter.rs) on Cloudflare. [Provider tests](../crates/spelter-cloudflare/src/remote/tests.rs) cover lost replies and ownership changes |
| Kubernetes lifecycle and image delivery | [API tests](../crates/spelter-kubernetes/tests/cluster.rs), [two-cluster tests](../crates/spelter-kubernetes/tests/contexts.rs) and [the registry test](../crates/spelter-kubernetes/tests/registry.rs) |
| What a plan shows is exactly what goes | [The guarantee harness](../crates/spelter-kubernetes/tests/guarantee.rs): for each of 155 scenarios, every object in the cluster by UID when the operation begins, every object seen while it runs, and every object after, compared with the plan in both directions, eight at a time, then everything seen in the whole run. Each row of its table of machinery cites where Kubernetes writes its evidence and must excuse something in a full run; what the [Kubernetes guide](kubernetes.md#what-holds-data) puts outside the guarantee, in sentences the harness checks are there, is recorded as outside the scope. `GUARANTEE=g35` runs one by tag or name; results are under `target/tmp/guarantee` |
| Role boundaries, HTTP traffic, migrations and queue recovery | [Links](../scripts/test_links.py) on [disposable kind clusters](../scripts/test_kubernetes.py) |
| Closed approvals, interruptions and proof checks | [SDK tests](../crates/spelter/tests/approval.rs), [CLI file checks](../examples/files/tests/approval.rs), [engine simulation](../crates/spelter-engine/tests/simulation.rs) and [theorems](../crates/spelter-engine/proof) |
| Shared state and migration | [Separate PostgreSQL sessions](../crates/spelter-postgres/tests/shared.rs) test locking and rollback. [CLI tests](../examples/files/tests/cli.rs) move a stage between stores |

### Compare local workflows

See [local measurements](benchmarks.md) to reproduce a Worker edit and a
two-file deployment cycle with `scripts/measure-local`. The comparison
uses the local CLIs and checks the resulting files and HTTP responses.

### Edit to plan

The [benchmark](../scripts/measure-links) copies Links into a standalone
Cargo workspace and uses a disposable kind cluster. Run the following
pair three times with the tools from the Kubernetes suite to collect 21
samples per stage.

```sh
CARGO_BUILD_JOBS=10 scripts/measure-links --samples 7
CARGO_BUILD_JOBS=10 scripts/measure-links --deployed --samples 7
```

Each run builds the host and the workload first. Each sample times a
complete `cargo spelter` command and parses its output. Each edit adds a
distinct HTTP response and must change the image digest. The deployed run
also checks the seven affected resources on each edit. Outside the timed
loop it applies the last edit with a Lean check, calls the new route and
removes the deployment.

On 16 December 2026 we ran both sets on a Ryzen 9 9950X3D with Linux
x86-64, Rust 1.96.1, ten Cargo jobs and rootless Podman. The table shows
medians across 21 warm samples per stage.

| Operation | Empty stage | Deployed stage |
| --- | ---: | ---: |
| `graph --json`, 35 resources and 85 edges | 0.126 s | 0.122 s |
| `document --closed`, including the image | 0.280 s | 0.266 s |
| `plan --json` without edits | 0.696 s | 0.744 s |
| Edit the gateway, then `plan --json` | 1.644 s | 1.638 s |

All 42 edits produced a plan in under two seconds. Empty-stage times
ranged from 1.564 to 1.809 seconds. With the app deployed they ranged
from 1.586 to 1.862 seconds. Debug information was off and incremental
compilation was on. These times exclude the first build, cluster setup,
rollout and Lean checks. A remote cluster will have different latency.

These were measured before Links had one `main`. The image is now the same
program built with `--cfg spelter_function`, so an edit to the stack
program rebuilds the image too. The image links with `rust-lld` for the
musl target. While building the new image, the planner checks the
previous digest on the cluster. A subsequent plan checks the cluster again.

### Packaging Lambda functions

A warm `document --closed` on an already built debug host took a median
of 0.522 s for Notes and 0.500 s for Jobs over seven runs. This includes
checking the release build and creating the zip. It excludes the Cargo
launcher, AWS calls and state. Reproduce from the workspace root with the
Lambda build tools installed. Discard the first invocation for each app.

```sh
cargo build --locked -p notes -p jobs
for app in notes jobs; do
    (cd "examples/$app" && time "../../target/debug/$app" document --closed --stage test >/dev/null)
done
```

This [workspace](../Cargo.toml) sets `opt-level = 2` for `zlib-rs` in
the dev profile. Other projects can opt into that setting in the workspace
manifest. Lambda uses the same compression level in both cases.

### Following a deployment through the engine

- [Planning](../crates/spelter-engine/src/engine/planning.rs) resolves references and orders groups.
  [Claims](../crates/spelter-engine/src/engine/claims.rs) identifies physical targets across provider configurations.
- [Approval](../crates/spelter-engine/src/engine/approval.rs) pins operations,
  checks the stage under lock and limits writes. The [Lean projection](../crates/spelter-engine/src/engine/approval/proof.rs)
  sends only records to the checker.
- [Execution](../crates/spelter-engine/src/engine/execution.rs) checkpoints
  [individual resources](../crates/spelter-engine/src/engine/execution/resource.rs)
  and runs [cleanup](../crates/spelter-engine/src/engine/execution/cleanup.rs).
  Deletion can run before a replacement only when specifically planned.

## Remaining gaps

The live AWS checks compare inline grants and exercise the allowed operations.
The [version-specific S3 binding](aws.md#reading-object-versions), instance
tags and pinned parameter versions have been tested against AWS Emulator.
A new live run and tests of denied AWS calls under each execution role
remain open.
The Cloudflare provider can bind existing resources to a Worker. Remote
provisioning for the full multi-Worker example remains open. The AI
tests use recorded model calls and local index data. They cannot establish
model quality, account permissions, or remote indexing latency.

The engine can [replace and repair peers](../crates/spelter-engine/tests/cycles.rs)
in cycles that use stable peer attributes, including references in resource
properties. External inputs can arrive during deployment. A cycle that needs
a value produced by applying one of its own peers still fails at plan time.
A local Lambda runs one request at a time. The caller observes a deadline,
but a timeout cannot interrupt code in a separate process.
Profile creation, external secret services, and hosted per-PR previews
remain open. The new login, remote log, and stage URL paths still need
verification on live services.

Lambda plans build the function. Direct uploads must fit the 50 MB limit
and `.spelter/artifacts` retains builds. The [upstream inventory](./provider-inventory.md)
shows the wider provider surface. Most services, workflows, domain modelling
and AI APIs remain unimplemented.

These records include earlier live deployments. A green local run does
not repeat those deployments. For limitations around Kubernetes storage,
charts and admission see the [Kubernetes guide](kubernetes.md).

## Layout

| Path | What it is |
| --- | --- |
| `crates/spelter-core` | The stack document, values and errors, and the contracts around the engine: what it asks of a provider, of a program and of a state store |
| `crates/spelter-engine` | The engine: plans and applies a document. It knows no language and no cloud |
| `crates/spelter` | The Rust SDK: typed resources, outputs, bindings, secrets, the function runtime and the command line |
| `crates/cargo-spelter` | Project discovery and the `cargo spelter` launcher |
| `crates/spelter-cli` | The command parser and JSON catalog shared by the launcher and Rust applications |
| `crates/spelter-macros` | `#[spelter::resource]`, `#[spelter::attrs]` and `#[derive(Bindings)]` |
| `crates/spelter-aws` | S3, Lambda, SQS, subscriptions and runtime bindings |
| `crates/spelter-cloudflare` | Local Wrangler configuration, Rust builds, Workers, assets, custom domains and D1 state |
| `crates/spelter-kubernetes` | Kubernetes workloads, raw objects, chart rendering, images and local development |
| `state-worker` | Stage-scoped access to state for GitHub Actions |
| `crates/spelter-postgres` | Shared state with stage locking |
| `examples/links` | HTTP services, Postgres, Redis, analytics and scheduled cleanup |
| `examples/files` | A provider that runs without an account |
| `examples/notes` | A bucket, a Lambda function with a URL, and a secret |
| `examples/jobs` | HTTP entry point, Lambda publisher and SQS consumer |
| `examples/edge` | Workers, service binding, KV and a queue |
| `examples/triage` | A private Worker with typed AI decisions and local fixtures |
| [Provider inventory](./provider-inventory.md) | Source index produced by [the inventory script](../scripts/alchemy_inventory.py) |
| [Parity checklist](./parity.md) | Tested Alchemy behaviours and the remaining work |
| `docs/foundation.md` | Why the foundation is shaped this way, what was measured, and what is left |
