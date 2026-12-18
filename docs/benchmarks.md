# Measuring local development

The [comparison script](../scripts/measure-local) runs two small applications
in temporary directories. The Worker test measures time to the expected
HTTP body. The Files test checks a deployment through drift and teardown.
Both launch the CLIs as separate processes and check their results.
The [workflow comparison](experience.md) covers the rest of the product.

## Local results on 16 December 2026

Spelter's main cost was the first Rust build. Even with dependencies
already installed, the first Worker response took 18.2 seconds and
the first Files plan took 11.1 seconds at the median. On a warm project,
Worker edits were close to Alchemy on Bun. Editing the Rust source and
replanning Files took longer than either Alchemy configuration.

The tables show medians from five fresh projects and five warm sessions
per tool. Each warm Worker session included five edits. Ranges give the
fastest and slowest observations. These samples come from one shared host.

| Worker, seconds | Spelter | Alchemy on Bun | Alchemy on Node |
| --- | ---: | ---: | ---: |
| First response, fresh project | 18.173 | 2.468 | 4.054 |
| Range across 5 fresh projects | 17.729–18.612 | 2.389–2.729 | 4.001–4.530 |
| First response, warm project | 1.054 | 2.507 | 4.176 |
| Save to new response, 25 edits | 0.886 | 0.908 | 1.520 |
| Range across those edits | 0.867–0.999 | 0.867–0.981 | 1.482–1.647 |
| Slowest request per valid edit | 0.204 | 0.881 | 1.494 |
| Syntax error to diagnostic | 0.169 | 0.157 | 0.255 |
| Correction to working response | 0.905 | 0.888 | 1.509 |

All three configurations served the expected new body after each edit.
No HTTP poll failed during the 25 valid edits per tool. Spelter kept
serving the previous body through all five syntax errors and their repairs.
The Alchemy example returned HTTP 502 in all five interrupted sessions on
both runtimes. Every session recovered.

| Files, seconds | Spelter | Alchemy on Bun | Alchemy on Node |
| --- | ---: | ---: | ---: |
| First plan, fresh project | 11.059 | 0.225 | 0.303 |
| Range across 5 fresh projects | 10.744–11.123 | 0.218–0.261 | 0.287–0.453 |
| Plan with dependency selection | 0.053 | 0.221 | 0.288 |
| Deploy one file | 0.054 | 0.229 | 0.292 |
| Deploy the rest | 0.053 | 0.242 | 0.307 |
| List state | 0.052 | 0.197 | 0.273 |
| Plan without changes | 0.053 | 0.224 | 0.283 |
| Edit source and plan | 0.364 | 0.219 | 0.279 |
| Deploy the update | 0.055 | 0.242 | 0.299 |
| Detect drift | 0.052 | 0.211 | 0.280 |
| Repair drift | 0.056 | 0.213 | 0.285 |
| Destroy | 0.055 | 0.223 | 0.287 |

A warm plan without changes took 53 ms of elapsed time with Spelter.
Changing the Rust source triggered compilation and linking. CPU time
sums user and system time across completed child processes, so parallel
builds can use many CPU seconds per second of elapsed time.

| Files, CPU seconds | Spelter | Alchemy on Bun | Alchemy on Node |
| --- | ---: | ---: | ---: |
| First plan, fresh project | 54.737 | 0.309 | 0.409 |
| Plan without changes | 0.059 | 0.306 | 0.388 |
| Edit source and plan | 0.988 | 0.307 | 0.392 |

The comparison used a Ryzen 9 9950X3D, Linux x86-64, a memory-backed
temporary directory and eight Cargo jobs. It ran with isolated process
and network namespaces, no cloud credentials and loopback HTTP. The
one-minute load average ranged from 1.86 to 6.50 at the start of the
timed runs on this 32-thread host. Tool order rotated between rounds.
Storage, host load, and CPU limits can all affect these results.
The Spelter launcher was built in release mode. The Rust applications
used dev builds. The [Alchemy packages](../scripts/comparison/package.json)
were version 2.0.0-beta.88. The tools were Rust 1.96.1, Wrangler 4.156.0,
worker-build 0.9.0, wasm-bindgen 0.2.130, Bun 1.4.5 and Node.js 24.22.3.

## Fresh-build reductions on 17 December 2026

After omitting dependency debug info in dev profiles, moving `spelter-macros`
to `syn` 3 without `full`, narrowing `futures` to `futures-util` in `spelter`
and `spelter-engine`, replacing `aws-sdk-ssm` in Lambda functions with
`aws-sigv4` and `aws-smithy-http-client`, gating `aws-sdk-sqs` behind the
optional `sqs` feature, and sharing the workspace `target` directory for host
builds in `cargo-spelter`, Files, Worker, and Notes were re-measured with
`CARGO_BUILD_JOBS=8` and `CARGO_NET_OFFLINE=true` in fresh memory-backed
temporary directories using the release launcher.

Each "After" entry is the median and range across 3 runs. One-minute host load
ranged from 7.70 to 19.61 on this 32-thread host during the runs (15.6–19.6
during Files, 13.0–14.7 during Worker `dev`, 7.7–17.0 during Worker and Notes
`graph`, versus 1.86–6.50 in the 16 December baseline) because other builds
were running concurrently.

| Scenario | Before (median) | After (median) | After range (3 runs) | CPU seconds (before -> after) |
| --- | ---: | ---: | ---: | ---: |
| Files fresh first plan | 11.059 s | 8.177 s | 8.040–8.319 s | 54.74 -> 36.61 s |
| Files edit-then-plan | 0.364 s | 0.313 s | 0.284–0.365 s | 0.99 -> 0.57 s |
| Worker fresh host (`graph`) | 12.9 s | 13.763 s | 11.223–16.737 s | — -> 65.29 s |
| Worker edit-then-plan host (`graph`) | — | 0.424 s | 0.405–0.914 s | — -> 0.74 s |
| Worker fresh first HTTP (`dev`) | 18.173 s | 18.715 s | 18.274–19.115 s | — |
| Notes (AWS) fresh host (`graph`) | 50.6 s | 46.285 s | 45.869–54.444 s | 321 -> 250.32 s |
| Notes (AWS) edit-then-plan (`graph`) | — | 1.536 s | 1.477–1.636 s | — -> 2.71 s |

For Notes, the release Lambda function binary
(`RUSTFLAGS="--cfg spelter_function" cargo build --locked --release -p notes --bin notes`)
shrank from 26,618,808 bytes (25.39 MiB) to 21,385,136 bytes (20.39 MiB), a
5.23 MB (-19.7%) reduction.

Where the gains came from:

- **Dependency debug info (`debug = 0` for `[profile.dev.package."*"]`)**
  drove most of the CPU and wall-time reduction on Files fresh builds (54.74 ->
  36.61 CPU s) and edit-then-plan link time (0.99 -> 0.57 CPU s), and reduced
  codegen/link work across Worker and Notes.
- **`syn` 3 without `full` in `spelter-macros`** removed `syn` 2 from Files
  and trimmed proc-macro compile work everywhere.
- **Narrowing `futures` to `futures-util` in `spelter` and `spelter-engine`**
  dropped `futures`, `futures-macro`, `futures-executor`, `futures-channel`,
  `futures-io`, and `futures-sink` from non-test builds.
- **Gating `aws-sdk-sqs` behind the `sqs` feature** removed `aws-sdk-sqs` from
  both host and function builds of stacks without queues (driving the 321 ->
  250.32 CPU s drop on Notes host builds and part of the Lambda binary drop).
- **Signing Lambda Parameter Store reads with `aws-sigv4` and
  `aws-smithy-http-client`** removed `aws-sdk-ssm` from function builds
  (accounting for the bulk of the -19.7% Notes Lambda binary reduction); host
  builds of Notes still compile `aws-sdk-ssm` for deployment.
- **Sharing the workspace `target` directory and omitting `--target host-tuple`
  when no default cross target is set** eliminates duplicate host dependency
  builds next to `cargo build` and `cargo test`, and moves Worker Wasm dev
  builds to `target/spelter/wasm` so parallel host and Wasm builds do not
  contend on the Cargo lock. Keeping `jiff` and `async-stream` and running
  under heavier concurrent host load (7.7–19.6 vs 1.9–6.5) kept Worker fresh
  wall time close to baseline.

Method: standalone projects in `/tmp` pointing at this checkout with
`[profile.dev.package."*"] debug = 0`, `CARGO_BUILD_JOBS=8`,
`CARGO_NET_OFFLINE=true`, no inherited `CARGO_PROFILE_DEV_DEBUG` /
`CARGO_INCREMENTAL` overrides, and no cloud credentials. Files and Worker
`dev` used `scripts/measure-local files --fresh --samples 3`,
`scripts/measure-local files --samples 3`, and
`scripts/measure-local worker --fresh --samples 3`.

## Dev-loop and host-build reductions on 18 December 2026

After all three providers moved onto one authoring shape, local loops were
re-measured on `cb7b72b` and then again after the optimizations below. All
runs used `CARGO_BUILD_JOBS=8`, `CARGO_NET_OFFLINE=true`, the release
`cargo-spelter` launcher, and scratch directories under `target/` on the same
32-thread Ryzen 9 9950X3D host (Rust 1.96.1, Wrangler 4.156.0, wasm-bindgen
0.2.130, kind 1.36 on rootless podman). Another build/cluster suite ran
concurrently on the host; one-minute load averages are recorded with every
number. Every entry is a median of at least three runs (nine edits across
three warm sessions for `measure-local` loops).

### Before and after

| Loop | Before median (range, load) | After median (range, load) | Failed polls |
| --- | --- | --- | --- |
| Worker starter cold `dev` | 31.688 s (31.113–41.005 s, load 9.90–11.48) | 21.711 s (19.477–22.113 s, load 11.17–11.65) | — |
| Worker starter warm `dev` | 1.712 s (1.665–1.777 s, load 7.61–8.63) | 1.913 s (1.796–3.020 s, load 8.69–10.85) | — |
| Worker starter edit (9 edits) | 1.918 s (1.874–2.066 s, load 7.32–8.95) | 0.843 s (0.787–1.860 s, load 8.48–10.92) | 0/9 -> 0/9 |
| Worker starter recover (3 edits) | 1.936 s (1.846–2.042 s, load 7.32–8.95) | 0.867 s (0.776–0.882 s, load 10.26–10.92) | 0/3 -> 0/3 |
| Multi-worker (`edge`) cold `dev` | 37.077 s (34.272–39.814 s, load 12.10–14.96) | 21.176 s (20.597–22.356 s, load 12.12–12.44) | — |
| Multi-worker (`edge`) warm `dev` | 2.226 s (2.182–3.574 s, load 10.46–12.35) | 2.518 s (2.410–4.257 s, load 9.25–10.97) | — |
| Multi-worker (`edge`) edit (9 edits) | 2.914 s (2.738–5.259 s, load 9.55–15.38) | 1.401 s (1.323–1.997 s, load 8.58–11.58) | 0/9 -> 0/9 |
| Multi-worker (`edge`) recover (3 edits) | 2.978 s (2.831–3.294 s, load 9.55–15.38) | 1.386 s (1.370–1.401 s, load 9.25–11.58) | 0/3 -> 0/3 |
| Kubernetes starter fresh `dev` | 69.949 s (66.946–74.203 s, load 8.72–14.33) | 67.760 s (65.962–73.004 s, load 21.15–25.69)* | — |
| Kubernetes starter warm `dev` (disposable) | 42.185 s (42.033–46.144 s, load 4.39–18.74) | 37.436 s (36.786–38.347 s, load 7.41–9.12) | — |
| Kubernetes starter warm `dev` (`SPELTER_DEV_CLUSTER`) | 42.185 s (42.033–46.144 s, load 4.39–18.74) | 3.118 s (3.014–3.171 s, load 9.86–15.76) | — |
| Kubernetes starter edit (9 edits) | 8.392 s (8.003–9.315 s, load 4.09–17.02) | 2.993 s (2.835–3.295 s, load 7.20–9.52) | 9/9 -> 0/9 |
| Kubernetes starter recover (3 edits) | 8.041 s (7.990–9.117 s, load 4.09–17.02) | 3.104 s (3.061–3.263 s, load 7.66–8.92) | 3/3 -> 0/3 |
| Kubernetes 4-workload (`links`) edit (3 edits) | 19.483 s (18.968–20.245 s, load 3.99–5.45) | 9.442 s (9.420–10.780 s, load 5.06–5.79) | — -> 0/3 |
| Files fresh first plan (3 runs) | 9.277 s (8.575–11.151 s, load 14.39–14.67) | 8.716 s (8.535–8.806 s, load 10.53–12.23) | — |
| Files edit-and-plan (3 runs) | 0.336 s (0.334–0.351 s, load 12.26–12.98) | 0.361 s (0.335–0.378 s, load 10.26–10.26) | — |
| Worker fresh first `graph` (3 runs) | 13.763 s (17 Dec, load 7.7–17.0) | 20.621 s (20.013–21.090 s, load 14.52–16.04) | — |
| Notes (AWS) fresh first `graph` (3 runs) | 46.285 s (17 Dec, load 7.7–17.0) | 62.767 s (60.499–63.337 s, load 16.27–19.15) | — |

\*Single warmup runs of Kubernetes starter fresh `dev` at load 9.36 and 18.50
measured 58.284 s and 58.735 s; the 3-run fresh series ran under heavy
concurrent host load (21.15–25.69). Single fresh runs of `links` dropped from
111.296 s (load 5.45) to 82.685 s (load 3.65–5.79).

### Which change bought which gain

- **Target-scoped Wasm flags, no local `--remap-path-prefix`, and `wasm-bindgen`
  CLI**: moving `--cfg spelter_function` to
  `CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS` eliminated host proc-macro
  and build-script recompilation between `dev` and `check` (0 compiled host
  units on `wasm` check after `dev`). Preferring the matching release
  `wasm-bindgen` 0.2.130 CLI cut Worker packaging from ~0.86 s (in-process
  debug `wasm-bindgen-cli-support`) to ~0.19 s (-0.67 s per edit and cold
  start).
- **Parallel native and Wasm compilation, fixture-only fast path, and
  `no_bundle` local configs**: running `cargo build` for host and Wasm in
  parallel in `cargo spelter dev` hid the ~14.5 s Wasm build inside the ~20 s
  native build (-10 to -16 s cold). Disabling esbuild bundling for
  self-contained local modules cut Wrangler startup by ~0.5 s.
- **Serving a handler edit before the native rebuild finishes**: the native
  program and the Wasm module are always both rebuilt. Where a scan of the
  source says the edit lies inside Worker handler bodies or `#[cfg(test)]`
  blocks, the module is served as soon as it is ready, after the program as
  last built has been run against it (`SPELTER_PREBUILT_MODULE`) to check
  every binding. The scan is a hint: the rebuilt program then runs too, and
  what it declares replaces what was served if the two differ. This cut
  Worker starter edits from ~1.09 s to 0.84 s and `edge` edits from ~1.88 s
  to 1.40 s (0.839 s and 1.414 s measured again on 18 December with the
  rebuild always run, nine edits each, no failed poll). Serving early on
  every edit would be as fast, but an edit to a handler and the program
  together would then answer requests with new code and old settings; the
  reload test refuses that.
- **Caching kind checks, CA bundle and OCI archives, direct `ctr` import,
  and 100 ms initial rollout polling**: eliminated repeated 330 ms `kind get
  kubeconfig` calls, repeated OCI archive packing within a deploy, and the
  temp-file `kind load` wrapper.
- **Parallel native + musl builds, `ring` SHA-256 in deployer image packing,
  faster `Phase::Dev` rollouts, and zero-downtime `port-forward` proxy**:
  replacing unoptimized debug `sha2` with `Artifact::content_digest` (`ring`)
  and deduplicating the uncompressed layer digest cut OCI packing from ~0.58 s
  to ~0.02 s; moving musl builds to `target/spelter/kubernetes` overlapped
  them with native builds (-6 s cold, -0.3 s per edit); setting
  `periodSeconds: 1` and `minReadySeconds: 0` strictly in `Phase::Dev` saved
  ~3.5–4 s per starter rollout and ~7–8 s on `links`; keeping the user's
  loopback port open behind a local TCP proxy while swapping `kubectl
  port-forward` eliminated all 9/9 failed edit polls. The proxy passes
  bytes both ways as they come and sends again only a GET, HEAD or OPTIONS
  that a stopping pod cut off; as first written it held back a request's
  body until the pod answered, which hung any larger than 16 KiB.
- **Opt-in reusable kind cluster (`SPELTER_DEV_CLUSTER`)**: skipping
  `kind create cluster` (~34.6 s) while destroying stack resources on exit
  cut Kubernetes warm starts from 42.185 s to 3.118 s (-39.1 s). As first
  written it also deleted, at startup, every namespace the stack declares
  by name; a review showed that takes other people's namespaces, and it was
  removed. A session now reuses only a cluster `cargo spelter dev` made and
  deletes nothing it cannot show to be its own.
- **Progress output on stderr**: omitting `--quiet` for non-`--json` native
  and target builds eliminated the 20–60 s silent startup window without
  altering `--json` streams.

### First builds, type-level keys, and `spelter-cloudflare` `testing`

- **First-build growth (`cargo build --timings`)**: Worker host builds grew
  to 267 units / 104.3 CPU s because the native deployer compiles `worker`,
  `js-sys` twice (4.11 s + 3.66 s), `wasmparser` (3.58 s),
  `wasm-bindgen-macro-support` (3.28 s), `wasm-bindgen-cli-support` (1.84 s),
  and `spelter-cloudflare` (5.16 s). Notes (AWS) builds 341 units / 301.2 CPU
  s, dominated by five AWS SDK crates (`aws-sdk-ssm` 36.3 s, `aws-sdk-iam`
  31.1 s, `aws-sdk-s3` 26.4 s, `aws-sdk-cloudwatchlogs` 25.3 s,
  `aws-sdk-lambda` 24.9 s) plus `aws-lc-sys` (14.2 s C build) and
  `spelter-aws` (6.6 s).
- **64-bit type-level `declare!` key (`crates/spelter/src/key.rs`)**:
  compared against a `type Key = ()` stub on warm incremental `cargo check
  --lib` (5 runs each, load 9.7–10.5), it added +5.9 ms on `examples/edge`
  (6 types), +9.5 ms on 50 `declare!` types (+0.19 ms/type), +17.2 ms with 10
  chained `Holds` checks, and +30.7 ms with 50 chained `Holds` checks (1,225
  pairwise 64-bit `KeyEq` evaluations, compiling without hitting
  `recursion_limit`).
- **`spelter-cloudflare` `testing` feature (`rusqlite` bundled SQLite +
  `wiremock`)**: adds 22 units (~5.0 CPU s: `libsqlite3-sys` C build 4.10 s,
  `rusqlite` 0.41 s, `wiremock` 0.36 s). On a fresh `cargo test --no-run`
  that work hides in parallel (18.874 s with `testing` vs 20.140 s without,
  within load noise), but on the first `cargo test --no-run` after `cargo
  build` / `cargo spelter dev`, enabling the dev-dependency feature compiles
  the 22 extra crates and rebuilds `spelter-cloudflare`, increasing test
  compile time from 0.856 s (0.745–0.871 s) to 13.774 s (13.441–14.757 s,
  load 10.3–13.0).

## Run it

Use Linux, Python 3, Rust and the [Worker tools](cloudflare.md#local-development).
Install the matching `wasm-bindgen-cli` for the fast development build.
The Alchemy comparison also needs Node.js, npm and Bun. Keep port 8777 free.
From the checkout root, prepare the dependencies once.

```sh
cargo fetch --locked
cargo build --locked --release -p cargo-spelter
npm ci --prefix scripts/comparison --legacy-peer-deps --ignore-scripts --no-audit --no-fund
```

Run one measurement at a time. Avoid running other builds. The script prints
progress and medians to stderr and writes individual samples as JSON to stdout.
Omit `--alchemy scripts/comparison/node_modules` to measure only Spelter.

```sh
export CARGO_BUILD_JOBS=8
scripts/measure-local worker --fresh --samples 5 --alchemy scripts/comparison/node_modules > worker-first.json
scripts/measure-local files --fresh --samples 5 --alchemy scripts/comparison/node_modules > files-first.json
scripts/measure-local worker --samples 5 --edits 5 --alchemy scripts/comparison/node_modules > worker.json
scripts/measure-local files --samples 5 --alchemy scripts/comparison/node_modules > files.json
```

The script uses the launcher's generated Worker pointed at this SDK
checkout, the [Rust Files example](../examples/files/src/main.rs) in a
standalone package, and two [Alchemy applications](../scripts/comparison).
It checks the package versions in `scripts/comparison/package.json` and
disables Cargo networking. The applications use local state and need no
cloud accounts. The script itself does not isolate a shell, network or
filesystem.

## How to read the measurements

`--fresh` creates a new application with an empty build directory for
every sample. Dependencies are already in the Cargo cache or available
through a shared `node_modules` directory. The warm series use a separate
project per tool and exclude session zero, the initial warmup. Timings
include command startup and the wait for results. They exclude package
installation, toolchain setup and generating the projects.

The script clears inherited `CARGO_PROFILE_DEV_DEBUG` and `CARGO_INCREMENTAL`
overrides. Generated projects keep debug information for the application crate
and omit it for dependencies (`[profile.dev.package."*"] debug = 0`). The
[Worker builder](../crates/spelter-cloudflare/src/build.rs) disables debug
information for Wasm in development. For comparisons with earlier runs,
`--no-debug` disables dev debug information for the whole application and
enables incremental builds.

### Worker

Both handlers return the same revision string. Each session starts a
fresh dev server. The script saves five edits, introduces a syntax error,
then fixes it with another revision. It requests a fresh connection every
25 ms after the preceding response, or every 40 ms during the invalid edit.
It counts errors, unexpected bodies and non-200 responses after startup.
The previous body is valid while a build is running. Each successful edit
must produce the expected new body. A long request can hide a short
interruption. The JSON includes the slowest observed request per edit.

### Memory during development

For a longer session, sample memory in a separate run. This requires
readable Linux `/proc` entries for the dev server and its descendants.

```sh
scripts/measure-local worker --memory --samples 1 --edits 60 \
  --alchemy scripts/comparison/node_modules > worker-memory.json
```

The `start`, `edit` and `recover` records report proportional resident
size (PSS) for the dev process tree. Linux apportions shared pages among
the processes that use them. `pss_kib` records the total between edits.
`pss_by_process_kib` groups that reading by process name.

During each wait for a new body, a separate thread reads the process tree,
pauses for 50 ms, then repeats. `pss_samples` counts those observations.
`max_sampled_pss_kib` and `max_sampled_by_process_kib` describe the largest
total observed and the processes present in that sample. Sampling can
affect latency, so this run contributes no times to the tables above.

One fresh launch and one 60-edit session per tool gave the following
results. The largest samples include short-lived build processes. They
are observations from successive scans of the process tree. The scans
are not simultaneous across processes and can miss brief peaks.

| Worker process tree, MiB | Spelter | Alchemy on Bun | Alchemy on Node |
| --- | ---: | ---: | ---: |
| Largest sample during first build and startup | 1,672 | 1,205 | 1,868 |
| Before the first edit, warm session | 459 | 1,043 | 1,989 |
| After edit 60 | 586 | 2,483 | 3,427 |
| Largest sample during the 60 edits | 1,066 | 2,733 | 3,658 |

Spelter's largest startup sample included 1,544 MiB of Rust compiler
processes. Its largest edit sample included 335 MiB in the linker.
Between edits, the `workerd` portion rose from 156 to 242 MiB. All 60
edits per tool reached the correct response without a failed poll.
These runs cannot establish a memory ceiling or distinguish caches
from leaks.

### Files

The first file contains a greeting. The second refers to the first file's
absolute path and byte count. Both implementations have a local file provider
and their own local state. The [TypeScript provider](../scripts/comparison/files.ts)
implements the operations needed for this test. Each session checks a
dependency plan, a partial deploy, a full deploy, stored resource names,
a no-op plan and a source edit. It then verifies the updated files, changes
one outside the stack, detects and repairs drift, and checks teardown.
The JSON also includes CPU seconds reported for completed child processes.

These are local CLI and compiler workloads. They cannot establish cloud
latency, large-graph throughput, model quality or application performance
under load. Results for larger projects belong alongside their own
measurements, such as [Links on Kubernetes](testing.md#edit-to-plan).
