# Checking Spelter

Run `python3 scripts/check core` with Git, Python 3.11+, Rust and the
`wasm32-unknown-unknown` target. The checkout [pins Rust](../rust-toolchain.toml).
On Unix use Bash for the Files walkthrough. Core checks local links, the
launcher, generated provider, formatting, Clippy, rustdoc, workspace tests,
[sign-in handoffs](../scripts/test_auth.py) using stand-ins and selected
runtime dependencies. Service tests are normally ignored by Cargo.

Run [`scripts/check`](../scripts/check) for all local suites.
[CI](../.github/workflows/check.yml) installs tools and splits the runs.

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
| `scripts/check proof` | Bash, jq and Lean 4.35.0 on PATH or via elan. Runs [lifecycle replay](../crates/spelter-core/proof), [policies](../crates/spelter-engine/proof), [Files approval](approvals.md), the Links credential query and [Worker publication](../crates/spelter-cloudflare/proof) offline. |
| `scripts/check kubernetes` | Linux x86-64, Docker or rootless Podman, kind, kubectl, Helm, skopeo, OpenSSL, curl, Lean and the Rust musl target. Runs real clusters, an independent generated app, a private TLS registry, a restricted publisher, Links, recovery, cleanup and reload. |
| `scripts/check edge` | Node.js 24, npm, Wrangler, `workerd`, and the Wasm target. CI installs `npm install --global wrangler@4.156.0 workerd@1.20261023.1`. The module build uses the wasm-bindgen library directly. Checks typed bindings, GitHub identity, conditional SQL, KV, queues, reload, drift, and a generated AI application. Compares Worker upload metadata for every binding kind and persisted logs with Wrangler's dry run. |

The simulation prints a seed when it fails. Run one case again with
`SIM_SEED=<seed> cargo test -p spelter-engine --test simulation`.
The proof suite clears `SIM_SEED` to replay the full simulation.

The compile-fail tests compare compiler output word for word, so a compiler
upgrade can change them. Regenerate with `TRYBUILD=overwrite` and read the
diff.

## What still needs live verification

- [AWS](aws.md#not-yet-verified-on-aws) tests use a private emulator.
  Earlier live tests predate alias and logging changes. Check denied
  operations as well as successful calls. Each local Lambda process handles
  one request at a time. A dev function can grow to ten environments.
  A timeout stops the caller waiting and cannot interrupt handler code.
- [Cloudflare](cloudflare.md#not-yet-verified-on-cloudflare) resource creation
  including Vectorize runs against a simulator. Search instances are borrowed.
  Recorded AI calls cannot assess quality, billing or remote index latency.
  Verify public stage URLs, logs, D1 migration, concurrent writers and lock
  recovery on a disposable account. Check [direct access](../state-worker)
  before changing state.
- The [Kubernetes harness](../crates/spelter-kubernetes/tests/guarantee.rs)
  compares UIDs against the plan in both directions. The [exclusions](kubernetes.md#what-holds-data)
  apply even on a passing run. The restricted publisher tests ConfigMap
  get, create and patch permissions. Other operations need their own review.
  `GUARANTEE=g35` selects a scenario. Inspect
  `target/tmp/guarantee`. Check managed registry pulls, ingress, admission
  and external authorization separately.
- Local tests do not establish live sign-in, log delivery, each provider's
  drift coverage or isolation of deployed tenant grants. Spelter has no
  shared profile manager, general external secret service, hosted preview
  scheduler or distributed trace viewer. One dev session handles one
  provider. Verify indirect access through bound services separately.

## Edit to plan

[Local benchmarks](benchmarks.md) measure specific edits and checked results.
Separate cold builds from warm edits. Toolchains, caches and hardware matter.
The [Links benchmark](../scripts/measure-links) targets an older example.
Update its route and resource checks before collecting new samples.

## Provider inventory

The [inventory script](../scripts/alchemy_inventory.py) counts direct source
declarations on demand. Counts cannot establish operation coverage,
especially for indirect factories.
