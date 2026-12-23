# Deploying a Rust stack

## What the launcher runs

The stack and its build scripts run as your user. Review them before any
command, including `document`. Ignore `target/` and `.spelter/` in Git. A
deployed stage needs its existing state, through `SPELTER_DIR` or a shared
backend.

`cargo spelter check` still runs build scripts and macros, but skips
linking, binding comparison and provider calls. `cargo spelter doctor`
checks tools, never an account, and can exit zero with optional tools
missing.

The launcher runs the entry point from its project root and passes the
Cargo target's `required-features`, so deployment dependencies can stay
optional. Moving a checkout can trigger fresh builds. CI and prepared
standalone projects use locked builds.

A standalone `spelter.rs` with no Cargo target can use the installed
command's SDK and Cloudflare provider. Cargo compiles it under
`target/spelter` and leaves the app's manifest and lockfile alone.

## Stages

One deployment holds the stage lock at a time. Keep the same backend and
provider configurations through cleanup. A fresh checkout with empty state
cannot recover ownership from names alone.

The stage is `--stage`, else `SPELTER_STAGE` from the process environment
or selected env file, else `live_$USER`. With `dev` or `--local`:

- The fallback is `dev_$USER`, and declarations default to registered
  local providers. A missing local provider fails.
- During `--local deploy`, explicit `.remote()` resources use their remote
  provider, and cleanup follows the provider recorded in state.
- The isolated `dev` server refuses remote declarations and checks locked
  state, including generations awaiting cleanup.

Keep local and remote deployments in separate stages, or one replaces the
other.

The username keeps its case, and unsupported characters become hyphens.
Existing state stays in its original stage: find the old name with
`state stages` and pass it, for example `--stage dev_sam`.

Run `cargo spelter dev` for one provider at a time. `dev -- COMMAND` runs a
trusted child with local access; treat it as having the session's
authority. Use the printed listener address. A hard kill can leave
resources behind, so check each host's cleanup rules.

## Dependencies and scopes

Resources may refer to each other in a circle, as two functions that call each
other do. What a resource knows of itself before it is written, such as its
generated name, can be used at once. Everything else, such as an ID the cloud
gives, puts the resource that has it first. The circle is written in that order
and deleted in reverse. When no order is left, the plan fails and names the
members, what each needs, and which names would break the circle.

A deploy that stops halfway has recorded every member whose name another one
uses, so the next deploy goes on with the same names. That is why the props of
such a member cannot wait for another member; its bindings can.

Explicit physical names must be unique wherever stages share them.

The stack program runs again in the host built with `--cfg spelter_function`.
Keep constructors and declarations safe to repeat, and move migrations to
actions. Arbitrary dependencies do not disappear from that build; the
[core suite](../scripts/check) checks specific deployer dependencies.

Nested `Bindings` structs compose under field names. A binding resolves to
the nearest ancestor or local declaration of its type, regardless of order,
and otherwise adds that type at the root. Spelter refuses that fallback
when it would discard a scope policy, adoption, client or local mode, or
hide a declaration by value or in a sibling or child; add the type where it
belongs. `cx.bind` shares an explicit handle with descendants, not
siblings. See [Notes scopes](../examples/notes/tests/scopes.rs).

**Upgrading a nested application** requires checking the plan. Earlier
versions gave a function in a scope without a bucket its own bucket in that
scope. It now uses the one at the root, and the scoped bucket can show as a
deletion. Add the type in that scope to keep it. Changing which bucket a
capability uses does not move data.

### Removal and adoption

On a full deployment, omitting a managed declaration requests removal.
Lookups are read-only. Retention releases ownership. Protection blocks
deletion and replacement until a separate successful deploy lifts it;
cleanup of older generations can still proceed. Review policy changes even
when the object is unchanged. Resource settings override scope defaults.
Conflicting declarations of one ID fail.

If a protected generator created a credential before an interruption but
state lacks its secret, protection prevents replacement. Check the public
ID in the refusal. If the credential is unused, revoke it at the provider
and deploy again. Otherwise leave it live and restore the stage from a
trusted backup.

- `.retain()` leaves the object.
- `.destroy()` consents to deletion, including data a service takes with
  it, even undeclared data. A plan reports only what the provider sees;
  check [Kubernetes exclusions](kubernetes.md#what-holds-data).
- Kept objects block deletion. Data and unknown contents need explicit
  consent on the deletion that takes them. A scope, type default or
  containing namespace cannot consent for another resource.
- Removal uses the recorded choice. Replacement and destructive updates
  use the current declaration.
- `.protect_if(false)` keeps the previous choice. `.retain_if(false)`
  selects destruction.
- Dev removes protection and authorizes destruction except where the
  resource itself asks for retention. Losing a disposable cluster still
  loses everything in it.

`.adopt()` allows taking over an eligible occupant, including on
replacement. `.adopt_if(false)` refuses foreign objects even under
`--adopt`, which still takes back a generation this stack and stage
released. Another managed generation or claimed object blocks adoption.
The engine records intent before a write. Reserving an address does not
acquire its occupant. A retry can restore a matching older generation
instead of cleaning it up. See [ownership](providers.md#find-the-object).

## What the compiler checks

Rust checks handler signatures, grants, declared variables and secrets,
host support and provider membership. The [SDK](../crates/spelter/tests/ui)
and [AWS](../crates/spelter-aws/tests/ui) tests show rejected programs and
their diagnostics. Use `#![deny(dead_code)]` to reject unused private grant
fields. This lint cannot establish least privilege: review the
[permissions](approvals.md), including implicit provider access. Keep the
provider linked with `Stack::provide` until its last resource is cleaned up.

## Planning and approval

`deploy` replans under the stage lock. Unknown outputs can mean conditional
updates. Known addresses are rechecked before writes, and even a relative
path that resolves differently can invalidate a plan. Late names may
resolve after upstream changes. A new takeover or larger action needs
confirmation; with `--yes` the deploy stops there, keeping earlier changes.
Review again before going on.

## Secrets

Keep ordinary variables public. Never put secrets in metadata or logs.

Use `secret!` to name a value supplied at deploy time. Spelter reads the
process environment first, then `.env` or the file given by `--env-file`,
and reports all missing values before applying changes.

A custom `SecretSource` can override `read`:

- Supply a public `HELP` message for failed reads. Spelter discards the
  reader's own error and any serialization diagnostics that could hold
  private values.
- Register it on a saved-plan host with `Stack::provide_secret::<MySource>()`
  so the host can read it without running the declaration. Use one type
  per source name.
- Return the same value at planning and execution. Spelter reads it again
  before the first write and refuses a changed value.

The in-memory plan and saved approval keep fingerprints. Resolution still
handles the plaintext briefly.

A deploy that uses a secret needs a key source for secret inputs, outputs
or resource attributes. Without one, Spelter stops before calling a
provider or writing state. A partial deploy that uses no secrets can use
plain state. Dev sessions use their own scratch key.

On a plain stage, the first plan with a key source prepares an envelope. A
saved plan carries it, and deploy installs it, even on an existing stage.
If the stage has rows, the plan warns you. If it had a key before, stop and
restore a complete protected backup.

Spelter ignores old `v1:` fingerprints: the plan shows an update and the
deploy sends the secret again. If the stage holds secret fingerprints or
encrypted records but no key record, restore a complete protected backup.

In handlers, use a typed `SecretValue`. Debug output is redacted, and
`.expose()` returns plaintext. Providers receive secret props at apply. See
[Lambda parameters](aws.md#variables-and-secrets),
[Worker uploads and dev files](cloudflare.md#variables-and-secrets)
and [Kubernetes key references](kubernetes.md#application-clients).

### Protecting a stage

Run **this version or newer on every deployer**, including CI, before
protecting a stage, and update the state Worker if you use it. Keep the
wrapping credential outside the repository, state store and saved plans.
Choose one source on the stack:

- A passphrase: `.state_passphrase_env("STATE_PASSPHRASE")` or
  `.state_passphrase::<MySecretSource>()`.
- A raw key: `.state_key(Secret::new(random_32_bytes))`.
- A key service: `.key_source(source)` for [AWS KMS](aws.md#stage-keys-in-aws-kms)
  or a trusted [`KeySource`](../crates/spelter-core/src/key.rs).

A custom source needs a stable public ID. Authenticate both names in
`generate`, `wrap` and `unwrap`. Generate an independent random 256-bit key
each time, and return only public parameters and ciphertext in the payload.
The default `public_error` discards source diagnostics; override it only
with sanitized messages.

Rust evaluates the arguments of `.key_source(source)` and `.state_key(key)`
before Spelter chooses a command, so keep credential reads out of them.
`.key_source_with(move || aws.kms(arn))` defers even building the source.

Dev and credential-free builds use their own random keys:

- In-process scratch stages and Kubernetes dev sessions use a
  process-local wrapping key.
- AWS emulator reloads share a private `dev.key` in the emulator's
  temporary directory.
- Cloudflare reuses `dev/dev.key` under the local development directory, so
  separate `dev --prepare` runs keep the same resource identities. The
  watcher reads that key directly, and a reload directory holds no copy.

Dev never discards an unreadable cache. If you have only run local tools,
delete the stage directory named in the error. Otherwise stop: the cache
may track remote objects that deleting it would leave unmanaged. Treat the
whole cache as private. Named deployments, including `deploy --local`,
use the configured source.

See [private generator fields](providers.md#observe-objects-that-produce-a-credential).

### Stored format

Back up a whole stage under lock, or use state export; copying single files
can mix generations. A protected archive uses `protected-v3` and includes a
wrapped key. Keep `key.json` with local state. PostgreSQL reserves the
`$key` row. D1 stores the archive. See [key sources](../crates/spelter-core/src/key.rs)
and [sealing](../crates/spelter-core/src/seal.rs).

A generated attribute record is byte 3, a random 12-byte nonce, then
AES-256-GCM ciphertext with its tag. Associated data binds the version,
stack, stage, resource ID and generation instance. The record covers the
whole typed attribute tree. The OS supplies each nonce. Tests check single
draws and repeated encryptions but cannot prove future uniqueness, and
Spelter has no counter. Track use across processes, machines, plans and
retries, and rotate each GCM key before [2³² encryptions](https://doi.org/10.6028/NIST.SP.800-38D),
including a raw wrapping key shared across stages.

Fingerprints also separate paths and domains. Retired properties keep their
original address. Outputs and saved source pins have separate domains.

A declared rename or scope move authenticates the old address, keeps the
instance and seals the data at the new ID. Rotation can re-encrypt retired
fingerprints without the original secret.

### Inspecting and rotating keys

`cargo spelter state --stage prod` shows the source and UTC wrapping time.
Without a configured source it checks only public metadata and row
structure. The time is descriptive. Key changes prompt unless given
`--yes`. Follow [direct D1 recovery](../state-worker/README.md#failure-and-recovery)
for envelope changes and last-row operations; refusal can follow provider
deletes.

To rewrap, run `cargo spelter state rewrap --stage prod --passphrase-env NEXT_STATE_PASSPHRASE`
with the old source configured. Give the **name** of an environment
variable, or configure `.next_key_source(new_source)`. Switch to the new
source before the next operation; the old envelope can still unlock the
same data key. To replace that key and re-encrypt the private records, run
`rotate-key` with the current source. Make a fresh plan after either.

Both commands hold the stage lock. After an interruption, try opening with
the new source, then the old one. A stale remote lock may need
[manual recovery](../state-worker/README.md#failure-and-recovery).

A published local `restore.json` is the committed stage. Readers use it
until the next writer finishes installing its files. If it is damaged,
preserve the directory and restore a complete backup; deleting the journal
can mix two stages. Keep the sources needed for your backups.

### What protection leaves exposed

Someone who can read or write the protected store without the key cannot
learn a secret, cannot make a resource receive a secret other than the one
the program gives it, and cannot make a deploy do something its plan does
not show for what it is.

They can destroy or roll back the state, or put the stage into any state an
honest history could have left. The next plan shows that work for review.
For example, an interrupted replacement can leave a new, unconfirmed
generation with the previous one retired for cleanup, or with
delete-before-create already gone. A plan that will make a new credential
says “Generate a new secret.” Review that line, the affected consumers and
any deletions before going on.

- A reader sees resource and secret names, locations, public attributes,
  dependencies, permissions, ownership, lifecycle, source ID, wrapping
  time, derivation parameters and ciphertext sizes. Sizes reveal the
  serialized length of generated values. The same value at the same
  address under the same key gives the same seal, even after a change.
- Trust the store and import only trusted archives. Nothing signs the whole
  stage or checks freshness. A writer can delete data, alter public
  records, restore a whole snapshot or replay an earlier version at the
  same authenticated address under the same data key. The address does not
  attest to the provider type, public links, physical target, current or
  retired status, or order. Replaying a whole generation with its original
  ID and instance can succeed. Lowering a recorded provider version makes
  the next deploy reapply it. Check the program, targets and state together.
- A writer can make a stage look new by removing **all** its state. A
  generator with no surviving dependency, input link or retired reference
  looks like a new declaration once its row is gone, so a deploy can create
  a new secret and leave the old remote object live and untracked. A stack
  output alone does not record where its value came from, and a writer can
  erase the references. Keep independent backups and review creates.
- The Worker checks the envelope stored in D1. It cannot verify ciphertext
  or stop a database administrator from replacing or clearing state, and
  its last-row rule does not protect single rows while others remain. Local
  and PostgreSQL stores likewise depend on access controls. A program that
  drops the configured source loses the key requirement once every sign of
  protection is gone.
- Old backups and saved plans keep their original exposure. Weak
  passphrases can be guessed offline. Losing every usable envelope or
  wrapping credential loses access. Rewrapping cannot revoke old copies.
- Scratch keys keep development apart from deployment credentials, but
  anyone with the whole dev cache can read its local key and records.
  Protect generated configs, local service data and logs as well as state.
- Deployer memory, swap, dumps, a compromised key service, a provider that
  receives a value and a program that exposes or logs it are not covered.
  Data keys and some working buffers are cleared on drop, and available
  library cleanup features are on. That narrows a window and promises
  nothing about other copies or process termination.

## Evolving a deployed stack

`.renamed_from("Old")` on a declaration keeps the physical resource. An ID
starting with `/` is relative to the stack root; other IDs are relative to
the current scope. A rename can free the old ID for a different object.

A lookup never takes ownership. Cross-stack reads use the last deployed
state. `cx.action("Migrate", input, run)` is a deploy step with a typed
output. Include every dependency in the input. Results are reused until
inputs change or you pass `--force`, and an interrupted action can run
again. [Command and build examples](../crates/spelter/tests/all/actions.rs)
show how to include file contents and verify the artifact.

Both plan and deploy accept `--adopt` and `--force`. `drift --json`
compares observed attributes with deployed state: exit 2 means drift, 3 an
interrupted deploy, 1 a failed check. An object someone else deleted and
made again is `replaced`; a deploy takes it over only with `--adopt`, and
removing the resource forgets it. A line that starts with `!`, or `by_hand` in
JSON, names what somebody added outside Spelter that no deploy or repair
removes, such as a [policy on a role](aws.md#what-somebody-added-to-a-role-by-hand).
Plans name it too.

`drift --repair` changes live objects under the stage lock from deployed
inputs, once it has printed the plan. In a terminal, `drift` alone prints that
plan too and asks. Repair checks ownership, leaves stack outputs alone, and
skips actions and private generators. It reads named secrets again and stops
if one is not the deployed value. Use `deploy --force` for a changed secret, or
one that is joined to other text or that the program holds itself, and `deploy`
to recompute mapped outputs or finish interrupted work. Repair can rewire direct
references, but a changed input to a closure needs the program. Pending
consumers stop stale inputs from being reused after a stop. `rewritten` marks
what had not changed itself and was written again because something it uses
was.

### Partial deployments

`plan`, `deploy`, `graph` and `permissions` include the dependencies of the
selected resources. Excluding a needed dependency fails with its path. The
program still runs to declare the graph, but Spelter skips deferred builds
and secret resolution outside the selection. `state ls` matches stored IDs
directly. A partial deploy leaves omitted resources and stack outputs
alone; use a full deploy for renames and to refresh outputs. See
[partial approvals](approvals.md#review-a-partial-deployment) for
replacement and cleanup rules.

### Use the CLI from a script

`cargo spelter commands` describes the installed launcher; run the stack
binary with `commands` for its pinned SDK. Check the exit status even with
JSON, since external tools can write plain stderr. `plan --check` returns 2
for changes, 0 for none and 1 on error. `--yes` accepts the initial plan.
Use a [digest](approvals.md) for a specific review.

### Inspecting providers and state

`cargo spelter providers` lists linked extensions. `auth status NAME`
checks the default client without evaluating the declaration. An env file
cannot select a profile. Provider listings include unmanaged objects; use
`state ls` for managed records.

`state delete ID` forgets a resource and leaves its objects and outputs in
place. Inspection never runs the program. Which resources it forgets:

- An unprotected resource with no dependents or unfinished work.
- One others depend on, only when drift reports its object `unowned`.
  Spelter reads that one object through its recorded provider, and the
  question names each dependent. If the program still declares the ID,
  the next deploy makes it again and points each dependent at it; the old
  object stays. If the object cannot be read, nothing is forgotten and the
  refusal gives the provider's reason. A dependency whose object is still
  this stack's stays.
- One drift reports `replaced`, even when protected: nothing can be given
  back to it, and the object in its place stays. If it is also unfinished,
  only while protected. An unprotected one is refused: remove it from the
  program and deploy, which forgets it, leaves the object in its place and
  deletes what earlier generations left.
- One whose object is gone and whose kind cannot be made again, such as a
  generated credential, under the same rules. The question says that the
  secrets state holds for it go too.
- A refused row, or one that refers to a missing row, even when protected,
  unfinished or in use, since such rows can block the deploy that would
  make them safe to forget.

A protected resource whose object someone else holds now stays until
protection is lifted.

To recover, run `cargo spelter state list --stage prod` and save a copy with
`cargo spelter state export --stage prod > recovery.json`. Both report
refused rows on standard error. Prefer a trusted backup. To give up
management, run `cargo spelter state delete ID --stage prod`, check every
current and retired object, and revoke any old credential still live. If
the resource is still declared and its object exists, the next plan or
deploy asks you to take it back with `deploy --adopt`.

A missing generator blocks its consumers. Forget each named consumer, then
run `cargo spelter deploy --adopt --stage prod`. If creating the generator
reveals an existing consumer, deploy asks to take it back and send the new
secret. With `--yes` the deploy stops before adoption; review the next plan
and deploy again.

A damaged or unauthenticated archive, including two rows claiming one
instance, needs a complete trusted backup. With a configured source,
protection inspection also authenticates the archive.

### Read application logs

Use the logical ID that `state ls` prints. `logs` reads deployed state
without evaluating a new declaration, and checks each source's recorded
destination and ownership before reading any line.

`cargo spelter logs -r Api --since 30m` shows recent history; `--tail`
follows new lines. Treat logs as sensitive. See [Lambda](aws.md#lambda-logs),
[Workers](cloudflare.md#logs) and [Kubernetes](kubernetes.md#workload-logs).

### Moving state

Local files are the default. For shared state, pass
`spelter_postgres::PostgresState::connect(config, tls).await?` to
`Stack::state` before building the app. Each active stage holds a
PostgreSQL session lock, so use direct connections or session pooling.

Pause deploys and take a private backup before moving a stage. With both
stores linked, the CLI locks both stages, copies and verifies the snapshot,
then clears the source. On Unix, the `files` example can use an absolute
socket directory in `SPELTER_POSTGRES_SOCKET`. `SPELTER_POSTGRES_DATABASE`
defaults to `postgres`.

With the Files PostgreSQL feature enabled, run `state migrate --stage demo --to postgres`,
then `--backend postgres plan --stage demo`, and verify the destination
before resuming.

`--backend` lasts for one invocation: keep selecting the destination or
change the stack's configured store. If interrupted after the copy, repeat
the original migration before deploying. A different snapshot at the
destination blocks the transfer.

You can also export from the old store, configure the program to use the
empty destination, and import there: `state export --stage demo > stage.json`,
then `state import stage.json --stage demo`. Check `plan --stage demo`.
Import only trusted snapshots. These commands change state, not the cloud.

Keep the archive private. It holds resource metadata, public values and any
encrypted attribute records, fingerprints and wrapped key. Resume
deployments from one store only.

Local state stores each resource in its own file. IDs such as `A_/B`,
`A/_B` and `A___B` stay distinct; ambiguous or overlong names use a digest.

There is no automatic Alchemy state transfer or general migration rollback,
and matching names do not establish ownership. Start in a fresh stage.
Check behavior locally and on the target: grants, separate changes to code,
dependencies and secrets, an empty second plan, an interrupted retry,
drift repair and teardown. Test rollback with a previous build and a
compatible schema. Keep the original deployment and state until you have
verified each physical identity and its data.

## Testing

Use `app.test()` from an async Rust test. The shared stage defaults to
`SPELTER_TEST_STAGE` or `test_$USER`; `.stage("pr-42")` overrides it.
`.deploy().await?` and `.destroy().await?` manage that stage across checks.
`.run()` deploys an isolated copy with a random suffix and tears it down
after success, an error or an unwinding panic. Killing the process or
cancelling the future can leave a stage behind. Protection and retention
still apply. `.local()` uses a stack's registered local providers; the
default uses the same providers as a normal deploy.
