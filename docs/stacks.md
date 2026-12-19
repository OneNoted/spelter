# Deploying a Rust stack

## Run a stack from the app

Set up the [launcher](../README.md#try-it). From the app or a subdirectory,
run `cargo spelter check`. It compiles the nearest project's host and, for
Cloudflare, Wasm. Cargo still runs build scripts and macros. This skips
linking, binding comparison and provider calls. `cargo spelter doctor`
checks tools, never an account. Missing optional tools can still exit zero.

- A package whose `src/main.rs` returns `spelter::App` and which depends on
  `spelter` is found as it is. See [Edge Notes](../examples/edge/Cargo.toml).
- If another binary returns `spelter::App`, set `bin = "notes"` under
  `[package.metadata.spelter]`, substituting your binary name. See
  [Notes](../examples/notes/Cargo.toml).
- Use a Cargo target named `spelter` to import application types. Either put it
  in `src/bin/spelter.rs` or declare a `[[bin]]` pointing to `spelter.rs` at
  the root. The launcher passes the target's `required-features`, which
  lets the application keep deployment dependencies optional.
- A standalone `spelter.rs` with no Cargo target can use the installed
  command's SDK and Cloudflare provider. Cargo compiles these sources
  under `target/spelter`, leaving the app's manifest and lockfile alone.

The launcher runs the entry point from its project root. Host builds stay
under `target/spelter/host`. Moving a checkout can trigger fresh builds.
CI and prepared standalone projects use locked builds.

The stack and build scripts run as your user. Review them before running
any command, including `document`. Ignore `target/` and `.spelter/` in Git.
Use the existing state for a deployed stage, via `SPELTER_DIR` or a shared
backend.

## Stages

One deployment holds the stage lock at a time. Keep the same backend
and provider configurations through cleanup. A fresh checkout with empty
state cannot recover ownership from names alone.

The CLI uses `--stage`, then `SPELTER_STAGE`
in the process environment or selected env file, then `live_$USER`.
With `dev` or `--local`, the fallback is `dev_$USER` and declarations default to
registered local providers. A missing local provider fails. During
`--local deploy`, explicit `.remote()` resources use their remote provider
and cleanup follows the provider recorded in state. The isolated `dev`
server refuses remote declarations and checks locked state including
generations awaiting cleanup. Keep local and remote deployments
in separate stages to avoid replacing one with the other.

The username keeps its case and unsupported characters become hyphens.
Existing state stays in its original stage. Use `state stages` to find
the previous name and pass it explicitly, for example `--stage dev_sam`.

Run `cargo spelter dev` for one provider at a time. Use `dev NAME` to choose
a service or `dev -- COMMAND` to run a trusted child with local access.
Treat the child as having the session’s authority. Use the printed listener
address. A hard kill can leave resources. Check each host's cleanup rules.

## How it works

The stack program records a document. Inspect it with `cargo spelter document`.
Only selected declarations and dependencies enter the graph. Passing a
`Output<T>` into another resource orders the two. Stable peer attributes
can break cycles. A cycle requiring a late output from a peer fails before
writes. Explicit physical names must be unique wherever stages share them.

A handler's `Bindings` fields request grants and supply connected clients
at startup. Nested structs compose under field names. The same program
runs again in the host built with `--cfg spelter_function`. Keep constructors
and declarations safe to repeat. Move migrations to actions. Do not rely on
arbitrary dependencies disappearing. The [core suite](../scripts/check)
checks specific deployer dependencies.

A binding resolves the nearest ancestor or local declaration of its type,
regardless of order. Otherwise it adds that type at the root. Spelter
refuses fallback when that would discard a scope policy, adoption, client
or local mode, or hide a declaration by value or in a sibling or child.
Add the type where it belongs. Use `cx.bind` to share an explicit handle
with descendants. Siblings cannot see it. See [Notes scopes](../examples/notes/tests/scopes.rs).

**Upgrading a nested application** requires checking the plan. Earlier
versions gave a function in a scope that adds no bucket a bucket of its own
in that scope. It now uses the one at the root, and the scoped bucket can
appear as a deletion. Add the type in that scope to keep it. Changing which
bucket a capability uses does not move data.

### Removal and adoption

On a full deployment, omitting a managed declaration requests removal.
Lookups are read-only. Retention releases ownership. Protection blocks
deletion and replacement until a separate successful deploy lifts it.
Cleanup of older generations can proceed. Review policy changes even when
the object is unchanged. Resource settings override scope defaults.
Conflicting declarations of one ID fail.

If a protected generator created a credential before an interruption
but state lacks its secret, protection prevents replacement. Check the
public ID in the refusal. If unused, revoke it at the provider and deploy
again. Otherwise leave it live and restore the stage from a trusted backup.

`.retain()` leaves the object. `.destroy()` consents to deletion including
data a service takes with it, even undeclared data. A plan can report only
what the provider sees. Check [Kubernetes exclusions](kubernetes.md#what-holds-data).
Kept objects block deletion. Data and unknown contents require explicit
consent on a deletion that takes them. A scope, type default or containing
namespace cannot give another resource consent. Removal uses the recorded
choice. Replacement and destructive updates use the current declaration.
`.protect_if(false)` preserves the previous choice. `.retain_if(false)`
selects destruction. Dev removes protection and authorizes destruction
except where the resource itself requests retention. Losing a disposable
cluster still loses everything in it.

`.adopt()` allows takeover of an eligible occupant, including on replacement.
`.adopt_if(false)` refuses foreign objects even under `--adopt`. That flag
still takes back a generation identified as released by this stack and
stage. Another managed generation or claimed object blocks adoption.
The engine records intent before a write. Reserving an address does not
acquire its occupant. A retry can restore a matching older generation
instead of cleaning it up. Check [ownership](providers.md#find-the-object).

## What the compiler checks

Rust checks handler signatures, grants, declared variables and secrets,
host support and provider membership. The [SDK](../crates/spelter/tests/ui)
and [AWS](../crates/spelter-aws/tests/ui) tests show rejected programs and
their diagnostics. Use `#![deny(dead_code)]` to reject unused private grant fields.
This lint cannot establish least privilege. Review the [permissions](approvals.md)
including implicit provider access. Keep the provider linked with
`Stack::provide` until the last resource is cleaned up.

## Planning and approval

`deploy` replans under the stage lock. Use [saved plans](approvals.md) for
independent review. Unknown outputs can mean conditional updates. Known
addresses are rechecked before writes. Even resolving a relative path
elsewhere can invalidate a plan. Late names may resolve after upstream
changes. A new takeover or larger action needs confirmation. `--yes`
stops. Earlier changes remain. Review again before proceeding.

## Secrets

Keep ordinary variables public. Never put secrets in metadata or logs.
Use `secret!` to name a value supplied at deploy time. Spelter checks the
process environment first, then `.env` or the file selected by `--env-file`.
It reports missing values together before applying changes. A custom
`SecretSource` can override `read`. Supply a public `HELP` message for
failed reads. Spelter discards the original reader error and serialization
diagnostics that could include private values. Register that type on a saved-plan
host with `Stack::provide_secret::<MySource>()` so the host can read it
without running the declaration. Use one type per source name. A reader
must return the same value between planning and execution. Spelter reads
it again before the first write and refuses a changed value. The in-memory
plan and saved approval retain fingerprints. Resolution still handles
the plaintext transiently.

A deploy that uses a secret needs a key. Configure a key source for secret
inputs, outputs or resource attributes. Without one, Spelter stops before
calling a provider or writing state. A partial deploy that uses no secrets
can use plain state. Dev sessions use their own scratch key.

On a plain stage, the first plan with a key source prepares an envelope.
A saved plan carries it. Deploy installs it, even on an existing stage.
If the stage has rows, the plan warns you. If it had a key before, stop
and restore a complete protected backup.

Spelter ignores old `v1:` fingerprints. The plan shows an update and
deploy sends the supplied secret again. If the stage holds secret
fingerprints or encrypted records but has no key record, restore a
complete protected backup.

Use a typed `SecretValue` in handlers. Debug output is redacted. Explicit
`.expose()` returns plaintext. Providers receive secret props at apply.
See [Lambda parameters](aws.md#variables-and-secrets),
[Worker uploads and dev files](cloudflare.md#variables-and-secrets)
and [Kubernetes key references](kubernetes.md#application-clients).

### Protecting a stage

Use **this version or newer on every deployer**, including CI, before
protecting a stage. Update the state Worker too if you use it. Keep the
wrapping credential outside the repository, state store and saved plans.
Choose one source on the stack.

For a passphrase use `.state_passphrase_env("STATE_PASSPHRASE")`.
Other choices are `.state_passphrase::<MySecretSource>()`,
`.state_key(Secret::new(random_32_bytes))`, and `.key_source(source)`
for [AWS KMS](aws.md#stage-keys-in-aws-kms) or a trusted
[`KeySource`](../crates/spelter-core/src/key.rs). Give a custom source a
stable public ID. Authenticate both names in `generate`, `wrap` and `unwrap`.
Generate an independent random 256-bit key each time. Return only public
parameters and ciphertext in the payload. The default `public_error`
discards source diagnostics. Override it only with sanitized messages.

Dev and credential-free builds use their own random keys. Use
`.key_source_with(move || aws.kms(arn))` to defer even constructing a
source. Rust evaluates arguments to `.key_source(source)` and
`.state_key(key)` in your program before Spelter can choose a command.
Keep credential reads out of those arguments. In-process scratch stages
and Kubernetes dev sessions use a process-local wrapping key. AWS emulator
reloads share a private `dev.key` in the emulator's temporary directory.
Cloudflare reuses `dev/dev.key` under the local development directory so
separate `dev --prepare` runs can keep the same resource identities.
The watcher reads that key directly. A reload directory holds no copy.
Dev never discards an unreadable cache. If you have only run local tools,
delete the stage directory named in the error. Otherwise stop. The cache
may track remote objects that deletion would leave unmanaged. Treat
the whole cache as private. Ordinary named deployments, including
`deploy --local`, still use the configured source.

See [private generator fields](providers.md#observe-objects-that-produce-a-credential).

### Stored format

Back up a whole stage under lock or use state export. Copying individual
files can mix generations. A protected archive uses `protected-v3` and
includes a wrapped key. Keep both `key.json` and `resources/$format.json`
with local state. PostgreSQL reserves the `$key` row. D1 stores the archive.
See [key sources](../crates/spelter-core/src/key.rs) and [sealing](../crates/spelter-core/src/seal.rs).

A generated attribute record starts with byte 3, followed by a random
12-byte nonce and AES-256-GCM ciphertext with its tag. Associated data
binds the version, stack, stage, resource ID and generation instance. The
record covers the entire typed attribute tree. The OS supplies
each nonce. Tests can check individual draws and repeated encryptions.
They cannot prove future uniqueness. Track use across processes, machines,
plans and retries. Rotate each GCM key before [2³² encryptions](https://doi.org/10.6028/NIST.SP.800-38D),
including a raw wrapping key shared across stages. Spelter has no counter.

Fingerprints also distinguish paths and domains. Retired properties retain
their original address. Outputs and saved source pins have separate domains.

A declared rename or scope move authenticates the old address, preserves
the instance and seals the data at the new ID. A provider schema upgrade
can move only fingerprints authenticated in the original properties.
Rotation can re-encrypt retired fingerprints without the original secret.

### Inspecting and rotating keys

Inspect the source and UTC wrapping time with `cargo spelter state --stage prod`.
Without a configured source this checks public metadata and row structure
only. Time is descriptive. Key changes prompt unless given `--yes`.
Follow [direct D1 recovery](../state-worker/README.md#failure-and-recovery)
for envelope changes and last-row operations. Refusal can follow provider deletes.

Run `cargo spelter state rewrap --stage prod --passphrase-env NEXT_STATE_PASSPHRASE`
with the old source configured. Specify the **name** of an
environment variable or configure `.next_key_source(new_source)`. Switch
to the new source before the next operation. The old envelope can still
unlock the same data key. Run `rotate-key` with the current source to
replace that key and re-encrypt the private records. Make a fresh plan
after either operation.

Both commands hold the stage lock. After interruption, try opening with
the new source, then the old one. A stale remote lock may need
[manual recovery](../state-worker/README.md#failure-and-recovery).
A published local `restore.json` is the committed stage. Readers use it
until the next writer finishes installing its files. If it is damaged,
preserve the directory and restore a complete backup. Deleting the journal
can leave a mixture of two stages. Keep the sources needed for backups.

### What protection leaves exposed

Someone who can read or write the protected store without the key cannot
learn a secret, cannot make a resource receive a secret other than the
one the program gives it, and cannot make a deploy do something its plan
does not show for what it is.

They can destroy or roll back the state. They can also put the stage
into another state that an honest history could have left. The next
plan shows that work for a person to review. For example, an interrupted
replacement can leave a new, unconfirmed generation with the previous
one retired for cleanup. With delete-before-create the previous one may
already be gone. A plan that will make a new credential says “Generate
a new secret.” Review that line, the affected consumers and any deletions
before proceeding.

- A reader sees resource and secret names, locations, public attributes,
  dependencies, permissions, ownership, lifecycle, source ID, wrapping
  time, derivation parameters and ciphertext sizes. Sizes reveal the
  serialized length of generated values. The same value at the same
  address under the same key produces the same seal, even after a change.
- Trust the store and import only trusted archives. There is no signature
  over the entire stage or freshness check. A writer can delete data,
  alter public records, restore an entire snapshot or replay an earlier
  version at the same authenticated address under the same data key.
  The address does not attest to the provider type, public links, physical
  target, current or retired status, or chronological order. Replaying a
  whole generation with its original ID and instance can still succeed.
  Lowering a generation's recorded provider version can trigger a
  schema upgrade again. The provider can move fingerprints only within
  that generation's authenticated properties. Check the program,
  deployment targets and state together.
- A writer can make a stage look new by removing **all** its state.
  A generator with no surviving dependency, input link or retired
  reference is indistinguishable from a new declaration if its row
  disappears. Deploy can then create a new secret and leave the old
  remote object live and untracked. A stack output
  alone does not record where its value came from. A writer can also
  erase the references. Keep independent backups and review creates.
- The Worker checks the envelope stored in D1. It cannot verify ciphertext
  or prevent a direct database administrator from replacing or clearing
  state. Its last-row rule does not protect individual rows while others
  remain. The local and PostgreSQL stores likewise depend on access
  controls. A program that drops the configured source loses the external
  requirement for a key when all signs of protection are gone.
- Old backups and saved plans retain their original exposure. An attacker
  can guess weak passphrases offline. Losing every usable envelope or
  wrapping credential loses access. Rewrapping cannot revoke old copies.
- Scratch keys isolate development from deployment credentials. Someone
  with the whole dev cache can read its local key and records. Protect
  generated configs, local service data and logs as well as state.
- This does not protect deployer memory, swap, dumps, a compromised key
  service, a provider that receives a value or a program that exposes or
  logs it. Data keys and selected working buffers are cleared on drop and
  available library cleanup features are enabled. That narrows a window.
  It promises nothing about other copies or process termination.

## Evolving a deployed stack

Use `.renamed_from("Old")` on a declaration to keep the physical resource.
An ID starting with `/` is relative to the stack root. Other IDs are relative
to the current scope. A rename can free the old ID for a different object.

A lookup never takes ownership. Cross-stack reads use the last deployed
state. Use `cx.action("Migrate", input, run)` for a deploy step that returns
a typed output. Include every dependency in the input. Successful results
are reused until inputs change or you pass `--force`. An interrupted action
can run again. [Command and build examples](../crates/spelter/tests/actions.rs)
show how to include file contents and verify the resulting artifact.

Both plan and deploy accept `--adopt` and `--force`. Run `drift --json` to
compare observed attributes with the deployed state. Exit 2 means drift,
3 means an interrupted deploy and 1 means the check failed. `drift --repair`
changes live objects under the stage lock. It uses deployed inputs,
checks ownership and leaves stack outputs
alone. It skips actions and private generators. Use `deploy` to supply
missing secrets, recompute mapped outputs or finish interrupted work.
Repair can rewire direct references. A changed input to a closure needs
the program. Pending consumers prevent reuse of stale inputs after a stop.

### Deploy part of a stack

Select one resource by path, unique leaf name, or a quoted glob. Repeat
`--include` to add another match. A single `*` matches within one path
component. Use `**` across scopes. In Files, `cargo spelter plan --stage demo --include Index`
includes Greeting. Excluding Greeting explicitly fails with the dependency path.

`plan`, `deploy`, `graph`, and `permissions` include dependencies of the
selected resources. The program still runs to declare the graph.
Spelter skips deferred builds and secret resolution outside the selection.
`state ls` matches the stored IDs directly. A partial deploy leaves omitted
resources and stack outputs alone. Use a full deploy for renames and
to refresh outputs. See [partial approvals](approvals.md#review-a-partial-deployment)
for replacement and cleanup rules.

### Use the CLI from a script

`cargo spelter commands` describes the installed launcher. Run the stack
binary with `commands` for its pinned SDK. Check exit status even with
JSON. External tools can write plain stderr. `plan --check` returns 2
for changes, 0 for none and 1 on error. `--yes` accepts the initial plan.
Use a [digest](approvals.md) for a specific review.

### Inspecting providers and state

`cargo spelter providers` lists linked extensions. `auth status NAME`
checks the default client without evaluating the declaration. An env file
cannot select a profile. Provider listings include unmanaged objects.
Use `state ls` for managed records. `state delete ID` forgets an unprotected
resource with no dependents or unfinished work. It leaves objects and
outputs in place.

A refused row or one that refers to a missing row can be forgotten even
if protected, unfinished or in use. Those rows can block the deploy that
would normally make them safe to forget. Inspection never runs the program.
Run `cargo spelter state list --stage prod` and save a copy with
`cargo spelter state export --stage prod > recovery.json`. Both report
refused rows on standard error. Prefer a trusted backup. To give up
management, run `cargo spelter state delete ID --stage prod`. Check every
current and retired object and revoke any old credential still live.
If the resource is still declared and its object exists, the next plan
or deploy asks you to take it back with `deploy --adopt`.

A missing generator blocks its consumers. Forget each named consumer,
then run `cargo spelter deploy --adopt --stage prod`. If creating the
generator reveals an existing consumer, deploy asks to take it back
and send the new secret. A deploy with `--yes` stops before adoption.
Review the next plan and run the deploy again.

A damaged or unauthenticated archive, including two rows claiming the
same instance, needs a complete trusted backup. With a configured source,
protection inspection also authenticates the archive.

### Read application logs

Use the logical ID that `state ls` prints. The CLI checks the recorded
destination and ownership of each source before it reads any log lines.
`logs` reads deployed state without evaluating a new declaration.

Use `cargo spelter logs -r Api --since 30m` for recent history or `--tail`
for new arrivals. Treat logs as sensitive. See [Lambda](aws.md#lambda-logs),
[Workers](cloudflare.md#logs) and [Kubernetes](kubernetes.md#workload-logs).

### Moving state

Local files are the default. For shared state pass
`spelter_postgres::PostgresState::connect(config, tls).await?` to
`Stack::state` before building the app. Each active stage holds a PostgreSQL
session lock. Use direct connections or session pooling.

Pause deploys and take a private backup before moving a stage. When both stores are linked, the
CLI locks both stages, copies and verifies the snapshot, then clears the
source. On Unix, the `files` example can use an absolute socket directory
in `SPELTER_POSTGRES_SOCKET`. The process variable `SPELTER_POSTGRES_DATABASE`
defaults to `postgres`.

With the Files PostgreSQL feature enabled, use `state migrate --stage demo --to postgres`,
then `--backend postgres plan --stage demo`. Verify the destination before resuming.

`--backend` lasts for one invocation. Keep selecting the destination or
change the stack's configured store. If interrupted after the copy,
repeat the original migration before deploying. A different snapshot at
the destination blocks the transfer.

You can also export from the old store, then configure the same program
to use the empty destination. Import only trusted snapshots. These commands
operate on state without changing the cloud.

Use `state export --stage demo > stage.json`, then `state import stage.json --stage demo`
at the destination. Check `plan --stage demo`.

Keep the archive private. It contains resource metadata, public values and
any encrypted attribute records, fingerprints and wrapped key. Resume deployments from a single store.

Local state stores each resource in a separate file. IDs such as `A_/B`,
`A/_B` and `A___B` are distinct. Spelter uses a digest for ambiguous or
overlong filenames. The next writer moves an old ambiguous file using the
ID recorded inside it. If two IDs previously overwrote one file, restore
the missing row from a backup before deploying.

There is no automatic Alchemy state transfer or general migration rollback.
Matching names do not establish ownership. Start in a fresh stage.
Check behavior locally and on the target, grants, separate changes to code,
dependencies and secrets, an empty second plan, interrupted retry, drift
repair and teardown. Test rollback with a previous build and compatible
schema. Preserve the original deployment and state until you verify each
physical identity and its data.

## Testing

Use `app.test()` from an async Rust test. The shared stage defaults to
`SPELTER_TEST_STAGE` or `test_$USER`. Use `.stage("pr-42")` to override it.
Call `.deploy().await?` and `.destroy().await?` to manage that shared stage
across checks. For an isolated copy with automatic teardown, use `.run()`.

Each run appends a random suffix to the stage name. The harness attempts
cleanup after success, an error or an unwinding panic. Killing the process
or cancelling its future can leave a stage behind. Protection and retention
policies still apply. Use `.local()` with a stack that registers local
providers. The default uses the same providers as a normal deploy.
