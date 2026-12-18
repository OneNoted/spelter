# Deploying a Rust stack

Read the [quick start](../README.md) first. See [saved plans](approvals.md) for a separate review and apply, or [providers](providers.md) for writing a resource type.

## Run a stack from the app

Install the Cargo command once from this checkout.

```sh
cargo install --locked --path crates/cargo-spelter
```

If you already use another version, build the local command instead. From
the checkout root, put the release directory first in this shell's path.

```sh
cargo build --release --locked -p cargo-spelter
export PATH="$PWD/target/release:$PATH"
```

In the app, put the resource declarations in ordinary Rust modules. Give
one entry point responsibility for selecting them, configuring providers
and state, and returning outputs. Choose one layout. Run `cargo check` to
update the project's lockfile after changing dependencies. The launcher
builds with `--locked`.

Run `cargo spelter` to see commands and `cargo spelter plan --help` to
inspect a command. Both work outside a project and skip compilation.
Run `cargo spelter doctor` to check Rust before the first build. Add
`worker`, `kubernetes`, or `aws` for the local tools that a project needs.
`--json` includes installation hints. A missing optional tool leaves the
exit code at zero. These checks do not start a development service or
verify an account.

Run `cargo spelter check` to type-check the deployment binary without
running it. A stack that depends on `spelter-cloudflare` also checks its
WebAssembly build, so code that only the Worker build compiles still
fails the check. Pass `--worker` to check that build for any stack. Cargo
still runs build scripts and procedural macros. Type checking skips
linking, binding comparison and provider calls.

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

From the app or any subdirectory, run

```sh
cargo spelter document --stage prod
cargo spelter plan --stage prod
cargo spelter deploy --stage prod
cargo spelter drift --stage prod --json
```

The command finds the nearest entry point and runs it from that project
root. Cargo builds the stack for the host even when the app targets Wasm.
Each project keeps the executable and build records under
`target/spelter/host`, including when Cargo normally shares a target
directory. Only resources selected by the stack and their dependencies enter
the graph. Adding an unrelated module cannot register another deployment.
The [CLI tests](../crates/cargo-spelter/tests/entry.rs) exercise all three layouts.

Two checkouts can have the same Cargo package names and different code.
The host and `test-provider` keep their builds inside the project. Rust
builds for Lambda and Kubernetes normally use the workspace's `target/`.
If Cargo uses a custom target directory, Spelter gives each workspace
its own subdirectory there. The standard Worker builder keeps its Rust
builds in the workspace. Moving a checkout can cause a fresh build.

The stack and build scripts run as your user. Review them before running
any command, including `document`. Ignore `target/` and `.spelter/` in Git.
Use the existing state for a deployed stage, via `SPELTER_DIR` or a shared
backend. A fresh checkout alone cannot establish ownership.

## Stages

The CLI uses `--stage`, then `SPELTER_STAGE`
in the process environment or selected env file, then `live_$USER`.
With `dev` or `--local`, the fallback is `dev_$USER` and declarations default to
registered local providers. A missing local provider fails. During
`--local deploy`, explicit `.remote()` resources use their remote provider
and cleanup follows the provider recorded in state. The isolated `dev`
server refuses remote declarations. Keep local and remote deployments
in separate stages to avoid replacing one with the other.

The username keeps its case and unsupported characters become hyphens.
Existing state stays in its original stage. Use `state stages` to find
the previous name and pass it explicitly, for example `--stage dev_sam`.

## How it works

**A program declares what should exist.** `cx.add(Notes)` touches nothing.
It records the bucket and returns a handle. What a program declares is a
*stack document*: plain data. `cargo run -- document` prints it.

**An engine plans and applies the document.** It compares the document with
the state of the last deploy, shows the plan, and does what the plan shows.
A resource that is no longer declared is deleted. The engine knows nothing
about Rust types, clouds or capabilities, which is what will let a program
in another language use the same one.

**Outputs order the deploy.** A handle's fields are `Output<T>`: typed values
that exist once the resource does. Passing one to another resource is what
makes the second wait for the first.

```rust
let bucket = cx.add(s3::Bucket::new("Logs"));
let name = bucket.name.map(|name| name.to_uppercase());   // Output<String>
let arn = interpolate!("{}/*", bucket.arn);                // Output<String>
```

**Stages are separate copies.** Each stage has its own state and generated
physical names (`notes-Api-prod-…`, `notes-Api-dev-sam-…`). Explicit names
must also be unique if the provider shares them across stages.

**Bindings are types.** `s3::GetObject<Notes>` is the permission, the
configuration and the client at once. A struct of them composes: one that
derives `Bindings` can be a field of another, so a service can own its
infrastructure and a function only needs to hold the service. What a
capability passes from the deploy to the running code travels under the
name of the field that holds it, so there is no environment variable to
name twice.

**Using a deployed resource from your Rust program.** After a successful
deploy, `deployment.resource::<s3::Bucket>("Notes")?` reads the typed
attributes. To read a note with your own AWS credentials, connect a client
to that deployment. Spelter checks the resource kind before connecting.

```rust
let read = aws.client::<s3::GetObject<notes::Notes>>(&deployment, "Notes").await?;
let note = read.get("shopping").await?;
```

**A declared type lives where it is added.** A capability that names
`notes::Notes` uses the bucket its own scope adds, or the nearest scope
above it. If no scope on the way to the root adds one, the bucket is
declared at the root. Moving a function into a scope never gives it a new,
empty bucket. The answer is settled when the program has finished, so the
order of the calls does not matter. Each tenant below adds its own bucket,
`Alice/Notes` and `Bob/Notes`.

Falling to the root is refused, before any plan, when it would lose what
the program meant. A scope with a removal policy, adoption, a provider
configuration or local mode of its own must add the types its functions
name: a bucket declared at the root would have none of those settings, and
could be built by another provider than the function's. The same holds
when a bucket of that name was added somewhere the scope cannot see, in a
child or a sibling scope, or by value instead of by type. The error names
the type, the scope and what was lost, and says to add the type in the
scope that should own it.

```rust
for tenant in ["Alice", "Bob"] {
    let tenant = cx.scope(tenant);
    tenant.add(notes::Notes);
    tenant.add(notes::api());
}
```

To give a part of the program a particular bucket, bind its handle. Child
scopes inherit the binding, and sibling scopes do not see it.

```rust
let shared = cx.add(spelter_aws::s3::Bucket::new("PublicNotes"));
let public = cx.bind::<notes::Notes>(&shared);
public.scope("Alice").add(notes::api());
public.scope("Bob").add(notes::api());
```

**Upgrading a nested application** requires checking the plan. Earlier
versions gave a function in a scope that adds no bucket a bucket of its own
in that scope. It now uses the one at the root, and the scoped bucket can
appear as a deletion. Add the type in that scope to keep it. Changing which
bucket a capability uses does not move data.

**A capability is ordinary code.** The [S3 implementation](../crates/spelter-aws/src/s3.rs)
implements `Bindings<lambda::Function>`. At deployment, `grant` resolves
the bucket, requests access and names the value to pass to the client.
At runtime, `connect` receives that value, the bucket name, and constructs
the S3 client.

From the repository root, inspect what the `read` field actually requests.
This runs the declaration without contacting AWS.

```sh
cd examples/notes
cargo spelter permissions --json | jq '.resources.Api.access.bindings.read'
```

The first statement allows `s3:GetObject` on objects in the Notes bucket.
The second allows `s3:ListBucket` on the bucket itself, so a missing key can
return `None`. Reading a specific object version is a [separate binding](aws.md#reading-object-versions).

**Resource policies travel with the declaration.** For example, protect a
bucket in production and refuse adoption even when the deploy uses `--adopt`.

```rust
cx.add(
    s3::Bucket::new("Logs")
        .protect_if(cx.stage() == "prod")
        .adopt_if(false),
);
```

- `.protect()` blocks deletion and replacement. To lift protection, deploy
  the resource under another policy first. The plan shows changes to
  protection and to what happens on removal even if the cloud object is
  unchanged. Check `protect` and `on_removal` (`delete`, `retain` or
  `destroy`) in each JSON change for a new value.

  A protected generator whose creation was interrupted is the one case
  where finishing the deploy can require a step outside the tool. If the
  provider made the credential but the stage has no record of its secret,
  protection prevents Spelter from replacing it. Check the public ID shown
  in the refusal. If nothing uses it, revoke it at the provider and deploy
  again. If anything uses it, leave it live and restore the stage from a
  trusted backup.
- `.retain()` leaves the physical object behind when the stack forgets it.
  `.destroy()` selects deletion, and is also the program's word that the
  object may go with whatever the service deletes along with it, such as
  what is in a Kubernetes namespace, including data the stack never
  declared. A plan names every object that goes with a deletion. It
  refuses one the plan keeps, always; one that holds data, or what could
  not be looked into, unless a deletion that takes it carries the word;
  and nothing else. Only the word on the resource itself counts: a
  scope's policy, a type's default or a containing namespace's word does
  not. State records it, so a removal or a destroy of the stage knows it
  once it is deployed; a replacement goes by what the program says now.
  `.protect_if(false)` preserves the previous choice, and
  `.retain_if(false)` is `.destroy()`. An update that deletes something,
  such as a StatefulSet's scale-down that deletes claims, is decided the
  same way, by what the program says now. A dev session is disposable:
  there every resource is declared with the word and without protection,
  so the session's cleanup deletes its stage with whatever is in it, but
  for what the program says `.retain()` on itself, which stays kept.
- `.adopt()` allows a takeover for this resource. A known target is checked
  during planning and again before creation or replacement. If a name only
  resolves during deployment, its dependencies may already have run.
  A replacement can also adopt an existing target. Spelter reports this
  in `adopting` and asks again if a takeover first appears during apply.
  Noninteractive approval refuses this expansion.
- `cx.with_removal_policy(RemovalPolicy::Protect)` and
  `cx.with_adoption(false)` set defaults for a scope and its descendants.
  An explicit resource policy wins. Conflicting declarations of the same
  ID are errors.

**Recovery uses physical identity.** The engine records intent before a
provider changes anything. If a later deploy returns to an earlier name, it
can restore that generation and take it off the cleanup list.

**The function does not carry the deployer.** Deploying builds the program a
second time with `--cfg spelter_function`. Under that flag the engine, the
command line, the providers and the cloud's control-plane clients are not
compiled. The build checks the result and refuses a binary that still has
the deployer in it.

## What the compiler checks

Each of these is a mistake that does not compile. Every row is a test: a
small program under `tests/ui` with the error the compiler must give.

| Mistake | The error (paths shortened) |
| --- | --- |
| Declaring a function that has no handler | `` `NoHandler` is not something a `Function` can be given `` |
| A handler whose first parameter is not a set of bindings | `` `Settings` is not something a `Function` can be given `` |
| Calling an operation that was not granted, such as `put` on a `GetObject` | ``no method named `put` found for struct `GetObject<B>` `` |
| [Invoking a function with the wrong event, or reading the wrong reply](../crates/spelter-aws/tests/ui/invoke_signature.rs) | ``expected `&String`, found `&{integer}` `` or ``expected `bool`, found `String` `` |
| [Giving a URL to a function that does not serve HTTP](../crates/spelter-aws/tests/ui/url_on_a_function_that_is_not_http.rs) | ``no method named `url` found for struct `Function<(), String, String>` `` |
| [Answering a queue with something other than the messages to retry](../crates/spelter-aws/tests/ui/handler_answers_a_queue_with_the_wrong_type.rs) | ``a handler of `Batch<Jobs>` cannot return `std::string::String` `` |
| Granting something no code uses, with `#![deny(dead_code)]` | ``field `uploads` is never read`` |
| Printing a secret | `` `spelter::Secret` doesn't implement `std::fmt::Display` `` |
| Writing a secret out as JSON | ``the trait bound `spelter::Secret: serde::Serialize` is not satisfied`` |
| Passing a secret to a prop that holds an ordinary value | ``the trait bound `Input<String>: From<Secret>` is not satisfied`` |
| [Building text from a secret](../crates/spelter/tests/ui/secret_interpolated_into_a_plain_prop.rs) and passing it there | ``the trait bound `Input<String>: From<Output<Secret>>` is not satisfied`` |
| [Building a Lambda environment variable from a secret](../crates/spelter-aws/tests/ui/secret_in_an_environment_variable.rs) | `` `Output<Secret>` cannot be an environment variable ``, with the note to use `spelter::SecretValue` |
| [Reading a secret that was never declared](../crates/spelter/tests/ui/secret_never_declared.rs) | `` `WriteToken` is not a declared secret ``, with the `secret!` line to write |
| [Reading a variable that was never declared](../crates/spelter/tests/ui/variable_never_declared.rs) | `` `MaxNoteBytes` is not a declared variable ``, with the `vars!` line to write |
| [Giving a secret to a host that cannot deliver one](../crates/spelter/tests/ui/secret_on_a_host_that_cannot_deliver_it.rs) | `` `SecretValue<WriteToken>` is not something a `Site` can be given `` |
| [Pointing an S3 capability's request at another bucket](../crates/spelter-aws/tests/ui/capability_addresses_another_bucket.rs) | ``no method named `bucket` found for struct `Get<'a>` `` |
| A provider reading a secret while it plans or deletes | ``no field `token` on type `&WidgetProps` `` |
| A forecast reading a generated password | ``no field `password` on type `&PublicIssued` `` |
| A resource type its provider does not list | `` `Pencil` is not in the list of resource types its provider manages `` |

Two more hold by construction and need no error.

- **Planning a function records its grants.** The handler receives its
  clients at startup. After a deploy, `Aws::client` can also connect to a
  resource from your machine using your own AWS credentials.
- **Each declared resource names its provider.** The stack builds it from
  the environment. If you remove the last declaration of a type, keep its
  provider available through `Stack::provide` until cleanup finishes.

## Planning and approval

A normal `deploy` plans and applies under the stage lock. Use
[`plan --out`](approvals.md) to review first and apply later.

- A provider says what a resource's attributes will be before it exists, as
  far as it can. A bucket's name and ARN follow from its identity, so the
  plan knows them and can plan everything that uses them exactly.
- A value nobody can know yet is shown as `<known after deploy>`. A resource
  that depends on one is planned as "may update": the deploy then updates it
  or leaves it alone.
- If a resource needs a larger action, such as a replacement, interactive
  deploys stop before it and ask. `deploy --yes` stops with an error.
  Earlier changes remain recorded. Review a new plan before continuing.
- For known targets, the engine checks the provider's physical addresses
  again before writing. Changing the directory that resolves a relative
  path can invalidate a plan even when the declaration is identical.

## Secrets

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

Without a key source, supplied inputs and outputs keep a salted fingerprint
(`v1:<salt>:<hash>`, PBKDF2-HMAC-SHA256 with 10,000 rounds). A reader of state
or a saved plan can test guesses. Use random credentials and keep both files
private. A stack without a source cannot store generated private attributes.

Code reads a declared secret through a `spelter::SecretValue<S>` field of
the struct its handler is given, on every host. It dereferences to a
`Secret`; a test builds one with `SecretValue::new("value")`. Each host
delivers it its own way, under the name of the declared type in capitals,
`WRITE_TOKEN` for `WriteToken`:

- A Lambda function's secrets are in an encrypted Parameter Store
  parameter. The role grants access to that parameter. The handler fetches
  the value once per cold start.
- A Worker's secret is a `secret_text` binding uploaded with the script,
  which Cloudflare keeps encrypted and never returns. In local Wrangler it
  is in a `.dev.vars` file beside the Worker's generated configuration that
  only its owner can read. See [Cloudflare](cloudflare.md#variables-and-secrets).
- A Worker's Secrets Store secret is not declared this way: it belongs to
  someone else and is looked up, through `secrets_store::Read<S>`.

For an application that just needs a credential under Kubernetes, prefer
a [typed key reference](kubernetes.md#application-clients). Only the name and
key are part of the declaration. The credential stays in the cluster.

- A changed supplied value appears as `<secret> → <secret>` in the plan,
  and a secret a handler is given appears as an update that says the field
  is given a different secret. Neither shows the value.
- A `Secret` redacts debug output and cannot be serialized or displayed.
  Access the value explicitly with `.expose()`. Providers receive the
  contents of secret props only during apply.

### Protecting a stage

Use **this version or newer on every deployer**, including CI, before
protecting a stage. Update the state Worker too if you use it. Keep the
wrapping credential outside the repository, state store and saved plans.
Choose one source on the stack.

```rust
let stack = Stack::new("shop").state_passphrase_env("STATE_PASSPHRASE");
```

Other choices are `.state_passphrase::<MySecretSource>()`,
`.state_key(Secret::new(random_32_bytes))`, and `.key_source(source)`
for [AWS KMS](aws.md#stage-keys-in-aws-kms) or a trusted
[`KeySource`](../crates/spelter-core/src/key.rs). Give a custom source a
stable public ID. Authenticate both names in `generate`, `wrap` and `unwrap`.
Generate an independent random 256-bit key each time. Return only public
parameters and ciphertext in the payload. The default `public_error`
discards source diagnostics. Override it only with sanitized messages.

A new stage uses the configured source from its first write. The first
plan prepares an envelope without installing it. A saved first plan
carries that envelope. Keep the key source configured in the program.
It tells the deployer to require an envelope on **every populated stage**,
even one holding only public data. If a protected stage loses its envelope, stop
deployments and restore a complete protected backup. If an older writer
exposed fingerprints, rotate those secrets too.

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
Only local Wrangler, build and emulator caches are disposable. If their
key record is missing, uses another source or fails authentication, dev
names the affected stage directory and rebuilds it. Stop if dev reports
remote objects. Deleting their state would leave them unmanaged. Treat
the whole cache as private. Ordinary named deployments, including
`deploy --local`, still use the configured source.

#### Converting stages that have never had an envelope

1. Stop deployments. Find an independent, trusted export from the last
   deployment. Check the inventory, dependencies and association of every
   generator with its instance. The old raw-key format authenticates the
   instance alone within the stack and stage. If the stage was ever
   protected, restore its latest protected backup instead. If you have
   no independent export, follow the additional steps below.
2. Run `cargo spelter state digest trusted.json --stage prod` on that
   export. This checks the stack and stage offline. The result is the
   stage name followed by a colon and the SHA-256 digest of the complete
   archive, including stack, stage, every current and retired generation
   and all outputs. It hashes the parsed archive serialized as compact
   JSON with object keys sorted recursively. Whitespace and object order
   do not affect the result.
3. Before changing the store, use the old deployer's `state export` or
   copy the complete store while writes are stopped. Keep that recovery
   copy separate from the independent export. The new build cannot export
   an unconverted legacy stage. For generated attributes written by
   337c41f configure **only** the original raw `.state_key(...)`. Otherwise
   configure the source you intend to keep. `.state_key` and `.key_source`
   set the same field. The last call wins.
4. Run `cargo spelter state protect --stage prod --digest '<digest>'`,
   substituting the entire result from step 2. A library caller passes
   `app.protect_state(&Options::stage("prod"), &digest).await?`.
   Under the stage lock, Spelter checks the stage and digest before
   generating a key. On mismatch, stop and investigate against the
   independent copy. Never authorize a mismatch by copying a new digest
   from the store. Conversion replaces generated records and marks all
   old input and output fingerprints for resealing, including retired
   inputs. It does not contact resource providers.
5. If the conversion used a temporary source, leave it configured and set
   `.next_key_source(new_source)`. Run `cargo spelter state rewrap --stage prod`
   (or use `--passphrase-env NAME` instead of setting the next source).
   Now replace the temporary source with the new one and remove the next
   source setting. Each stage needs its own conversion and rewrap.
6. **Without an independent export only**, replace every generator as
   described below before deploying. **On both paths**, make a fresh full
   plan and review it before deploying.
   A pending input says “Send its current value again.” Even an unchanged
   secret is sent again and sealed from its current value. The resource
   macro rejects `immutable` on a secret property. Unselected inputs wait
   until selected. Retired entries are for cleanup only. Private outputs
   are resealed on the next full deploy. Even if this is the only change,
   `plan --check` exits with code 2.

**Without an independent export**, compare the program and deployment logs
with the actual provider accounts, object IDs, owners and consumers. Check
current and retired dependencies and investigate any discrepancy before
continuing. If you can account for the resources but cannot verify the
old secret associations, use `cargo spelter state digest --stage prod` in
step 2. It locks the store and identifies exactly what you reviewed. It
proves nothing about the store's history. Back up and convert as above.

Only on that unverified path, **replace every generator** in step 6.
Change a replacement property or give it a new logical ID without a
rename and connect every consumer to the new value. Review the full
plan for “Generate a new secret.” at each generator, all consumer writes
and the order of deletions. Deploy, verify each consumer and revoke any
old credentials that remain active. This removes reliance on every
unverified old association. Conversion also discards old fingerprints,
so supplied secrets come from the program again. Rotating the stage key
alone would preserve the old generated values.

Conversion is **in place only**. If all you have is a trusted 337c41f
raw-key archive, use the original deployer and original raw key to import
it into an empty, isolated store. Stop the old deployer. With this build,
supply the digest of the original trusted export, convert the restored
stage in place, then export or migrate it. No current command imports
legacy ciphertext directly. The unreleased `protected-v2` format has no
conversion path. Recover a trusted pre-v2 backup or use the build that
wrote it to manage the stage until you can safely tear it down and recreate it.

Declare provider-generated values as direct `Secret<T>` or
`Option<Secret<T>>` fields of a `#[spelter::attrs]` struct. The engine
decrypts prior values during planning for downstream inputs. The provider's
[planning view](providers.md#observe-objects-that-produce-a-credential)
contains only public fields.

### Stored format

An unprotected archive has numeric format `1`. A protected archive has
format `"protected-v3"` and a `key` with public `source`, `wrapped_at`
(Unix seconds) and `payload`. D1 stores this archive. PostgreSQL reserves
the row `$key` for the pair of format and envelope. Local state keeps `key.json` and a version marker
`resources/$format.json`. Back up the directory as a unit under the lock,
or use state export. Copying individual files during a write can mix
generations.

Local wrapping uses AES-256-GCM. A passphrase uses
[Argon2id v19](https://www.rfc-editor.org/rfc/rfc9106.html#section-4)
with 64 MiB, three passes, four lanes, a fresh 16-byte salt and a 32-byte
result. The envelope authenticates the source, stack, stage and derivation
parameters. [HKDF-SHA256](https://www.rfc-editor.org/rfc/rfc5869#section-3.2)
derives separate working keys for attributes and fingerprints.

A generated attribute record starts with byte 3, followed by a random
12-byte nonce and AES-256-GCM ciphertext with its tag. Associated data
binds the version, stack, stage, resource ID and generation instance. The
record covers the entire typed attribute tree. The OS supplies
each nonce. Tests can check individual draws and repeated encryptions.
They cannot prove future uniqueness. Track use across processes, machines,
plans and retries. Rotate each GCM key before [2³² encryptions](https://doi.org/10.6028/NIST.SP.800-38D),
including a raw wrapping key shared across stages. Spelter has no counter.

A `v3:` seal is base64 of [AES-256-SIV](https://www.rfc-editor.org/rfc/rfc5297#section-4)
ciphertext over a freshly salted digest or the conversion marker. Its
associated data includes the version, stack, stage, domain and full path.
Resource inputs also include the resource ID and instance. Retired
properties retain their original input address. Stack outputs have their
own domain. Saved source pins use a third domain with the source name
and an empty path. A list index is a number and a map key is a string.

A declared rename or scope move authenticates the old address, preserves
the instance and seals the data at the new ID. A provider schema upgrade
can move only fingerprints authenticated in the original properties.
Rotation can re-encrypt retired fingerprints without the original secret.

### Inspecting and rotating keys

```sh
cargo spelter state --stage prod
cargo spelter state rewrap --stage prod --passphrase-env NEXT_STATE_PASSPHRASE
cargo spelter state rotate-key --stage prod
```

The first command prints the source and UTC wrapping time or `null` if
no envelope is required or recorded. Without a configured source it reads only public metadata and checks row structure. The time is
descriptive metadata. Key changes ask for confirmation unless given `--yes`.

For D1 the state Worker can install the first envelope. It refuses to
drop or replace an existing envelope or remove the final resource row.
Use local direct D1 access with `SPELTER_STATE_URL` unset for `state rewrap`,
`state rotate-key`, `destroy` of a populated stage, `state delete ID`
(`state rm ID`) on its last resource, and any `deploy` or saved `apply`
that removes the last row, even temporarily. Also use direct access to
migrate out of D1, write an unkeyed archive with no rows, list stages
or unlock a stale lock. A refusal can occur after provider deletes.
Stop deployments and check drift with direct access before resuming.
See [Worker recovery](../state-worker/README.md#failure-and-recovery).

Run `rewrap` with the old source configured. Specify the **name** of an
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

### What the tests check

| Guarantee | Test |
| --- | --- |
| The local marker and archive must agree with the envelope, including during row replacement. The old numeric reader rejects the protected format. PostgreSQL also versions a key-only stage. The unreleased v2 format is refused. | `obsolete_protection_names_the_incompatible_format_and_recovery`, `protected_format_blocks_old_readers_even_without_rows`, `protected_row_replacement_keeps_the_archive_barrier_during_recovery`, `postgres_requires_a_versioned_key_even_without_resources` |
| Unkeyed fingerprints permit offline comparisons. Conversion requires a full-stage operation pinned to a stage and digest. A configured source is never invoked by a normal plan or deploy on populated state missing its key. | `conversion_requires_the_pinned_stage_and_every_part_of_the_trusted_snapshot`, `only_unkeyed_state_and_approvals_accept_a_guess`, `nonempty_unkeyed_stages_stop_before_source_contact` |
| Conversion discards matching and differing digests. Both tests of the same input produce the same plan and provider calls, even if the provider would ignore a token change. | `conversion_discards_matching_and_different_digests_before_planning` |
| Only explicit protection with the original raw key converts the 337c41f fixture. Migration preserves the result. Pending output resealing alone changes the plan and exit code. | `plan_check_reports_output_only_resealing_until_applied`, `raw_337c41f_requires_explicit_protection_and_survives_migration` |
| Lost key records, old fingerprints and legacy ciphertext stop the tested operations. A committed conversion survives interrupted installation. | `lost_keys_and_old_writes_stop_before_provider_calls` |
| Drift, repair, export and rewrap authenticate output seals even with no resources. Rewrap checks before contacting the destination. | `drift_and_export_authenticate_outputs_even_without_rows` |
| The first protected cycle records both reservations and the envelope before provider writes. Saved first deploys install the reviewed envelope. Changing the reviewed key or installation state fails the corresponding approval check. | `the_first_protected_deploy_commits_both_reservations_with_the_key`, `a_saved_unkeyed_first_deploy_cannot_install_a_source`, `approval_and_in_memory_apply_check_the_exact_key_transition` |
| A different resource ID fails authentication for both records and fingerprints even when the instance travels with the data. Empty instances and duplicates across rows or within a row are refused. | `conversion_requires_the_pinned_stage_and_every_part_of_the_trusted_snapshot`, `relabelled_records_fail_even_when_the_original_row_is_gone`, `histories_refuse_repeated_instances_before_a_move` |
| Interrupted creates, updates and replacements must be valid checkpoints. New generator credentials are disclosed in the plan. | `every_status_and_record_edit_is_rejected_or_has_a_lifecycle_witness`, `generator_attempts_require_history_or_disclose_the_new_secret`, `adopting_a_generator_discloses_the_new_secret` |
| A current dependency, retired dependency or input link to a missing generator blocks recreation for remote and state-only generators. Former IDs count. | `a_remote_generator_requires_its_row_only_after_a_consumer_refers_to_it`, `missing_referenced_generator_stops_before_regeneration` |
| Replacement and retirement preserve readable fingerprints. Substitution at a different instance or path fails. | `seals_follow_replacements_and_refuse_other_rows_or_paths`, `working_keys_and_fingerprint_addresses_separate_domains` |
| Declared moves and provider property renames authenticate the old address before resealing, including retired properties. | `a_retired_property_must_authenticate_before_a_provider_rename`, `a_copied_state_restores_generated_secrets_and_authenticates_the_record`, `declared_scope_moves_reseal_inputs_at_the_new_address`, `moves_and_schema_upgrades_require_the_original_authenticated_path`, `provider_upgrades_reseal_renamed_secret_properties` |
| Reusing a data key across stacks or stages changes both working keys. Typed paths, output and named source domains are distinct. | `working_keys_and_fingerprint_addresses_separate_domains`, `traversal_distinguishes_list_indices_from_numeric_map_keys`, `saved_source_pins_only_open_for_the_named_source` |
| Local sources generate distinct test keys. Copied envelopes and edits to the bound attribute address fail authentication. | `local_sources_bind_the_stage_and_keep_the_two_keys_separate`, `attributes_authenticate_the_complete_generation_address`, `copied_envelopes_and_attributes_fail_authentication` |
| The Worker checks the owner, stored envelope and last row in the write. It rejects duplicate top-level labels and explicit null keys. A policy refusal is distinct from a stale owner. | [the SQL fences every write, hides the owner and releases by exact ID](../state-worker/index.test.js), `worker_refusal_is_distinct_from_a_lost_lock` |
| Empty passphrases and unrecognized profiles are refused. Local wrapping authenticates the complete profile and source. | `only_the_published_profile_and_nonempty_passphrases_are_accepted`, `envelope_authenticates_the_source_and_the_complete_profile` |
| Two encryptions of the same bytes use distinct nonces from the OS random source. | `repeated_gcm_writes_use_fresh_os_nonces` |
| A source that cannot reopen its generated or rewrapped key, a repeated rotation key and a failed final verification prevent publication. Rewrap rejects a mismatched archive format. | `rotation_checks_the_format_before_opening_a_key`, `every_install_checks_the_source_before_publishing` |
| The CLI reports wrapping metadata and rotates passphrases without printing the test credentials. Failed custom source diagnostics are redacted. | `state_commands_show_only_metadata_and_rotate_passphrases`, `a_failed_source_change_preserves_the_old_key_and_redacts_errors` |
| Rewrap preserves rows and outputs. Data-key rotation changes both. Each tested local write interruption leaves the old or committed stage readable. A damaged journal names the recovery path. | `rotation_recovers_at_every_file_write`, `a_damaged_restore_journal_names_the_file_and_recovery` |
| PostgreSQL rolls back either rotation at every injected statement failure. | `rotation_rolls_back_after_each_postgres_write` |
| The four stores preserve envelopes across row replacement and reject superseded writers in the shared checks. | [Fencing suite](../crates/spelter-core/src/state/fencing.rs), including `d1_fences_envelopes_and_replaces_the_complete_stage` on SQLite |
| Loopback KMS checks both context names, rejects wrong keys and Regions, distinguishes disabled and pending keys, and retries throttling and service errors without displaying response bodies. | `kms_binds_both_paths_to_the_stage`, `kms_distinguishes_wrong_key_region_disabled_and_pending_deletion`, `kms_retries_temporary_failures_and_only_reports_public_codes` |

The dev and build checks are `dev_deploy_reload_and_teardown_never_read_the_configured_source`,
`cached_dev_uses_only_its_own_private_key_across_rebuilds` and
`a_stack_without_a_worker_has_nothing_to_build`.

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
  serialized length of generated values. Comparing successive states for
  the same input under the same key can reveal whether it changed.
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
- A conversion digest identifies one snapshot. It proves neither its
  origin nor its freshness. Converting an already altered legacy copy
  can preserve a swapped secret. Keep the trusted export independent.
  The command does not save authorization for a later conversion.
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

```rust,ignore
let files = cx.add(s3::Bucket::new("Files").renamed_from("Uploads").versioning(true));
let domain = StackRef::new("network", "prod").output::<String>("domain");
let shared = cx.lookup(s3::Bucket::new("Shared").name("existing-bucket"));
```

A lookup never takes ownership. Cross-stack reads use the last deployed
state. Use `cx.action("Migrate", input, run)` for a deploy step that returns
a typed output. Include every dependency in the input. Successful results
are reused until inputs change or you pass `--force`. An interrupted action
can run again. [Command and build examples](../crates/spelter/tests/actions.rs)
show how to include file contents and verify the resulting artifact.

Use `plan --json` for a machine-readable review. Inspect `target` for known
physical addresses, `props` for new or changed inputs and `access` for the
before and after permissions. `access.requires_review` flags a request
that Spelter cannot establish was already permitted. For the complete list
of named secrets, binding statements and additional provider requests,
inspect `permissions FILE --json`. The JSON omits executable work and
secret values. A separate `deploy` invocation plans again.

Both plan and deploy accept `--adopt` and `--force`. Run `drift --json` to
compare observed attributes with the deployed state. Exit 2 means drift,
3 means an interrupted deploy and 1 means the check failed. `drift --repair`
uses the last deployed inputs, checks ownership and leaves stack outputs
alone. It skips actions and private generators. Use `deploy` to supply
missing secrets, recompute mapped outputs or finish interrupted work.

### Deploy part of a stack

Select one resource by path, unique leaf name, or a quoted glob. Repeat
`--include` to add another match. A single `*` matches within one path
component. Use `**` across scopes. The following commands run in `examples/files`.

```sh
cargo spelter plan --stage demo --include Index
cargo spelter deploy --stage demo --include Greeting
cargo spelter state ls --stage demo --json
cargo spelter deploy --stage demo
```

`Index` reads `Greeting`, so the first plan includes both. The partial
deploy creates only `Greeting` on an empty stage. The last deploy adds
`Index` and writes the stack outputs. An explicit `--exclude Greeting`
alongside `--include Index` fails and reports the dependency path.

`plan`, `deploy`, `graph`, and `permissions` include dependencies of the
selected resources. The program still runs to declare the graph.
Spelter skips deferred builds and secret resolution outside the selection.
`state ls` matches the stored IDs directly. A partial deploy leaves omitted
resources and stack outputs alone. Use a full deploy for renames and
to refresh outputs. See [partial approvals](approvals.md#review-a-partial-deployment)
for replacement and cleanup rules.

### Use the CLI from a script

`cargo spelter commands` describes the installed SDK as JSON. It includes
positional arguments, flags, aliases, choices and conflicts. The launcher
can answer even when a project has a compiler error. Root options apply
to stack commands. Commands marked `"launcher": true` run in the Cargo tool.

If a project pins another SDK version, run its stack binary with `commands`
to inspect that version. `cargo spelter providers` lists extensions linked
into the project's binary. It compiles the stack and skips declaration.

`plan --check` exits 0 when no resource or management change is planned,
2 when there are changes, and 1 on error. Use `plan --check --json` to
inspect the changes. `deploy --dry-run --json` also prints a plan.
`deploy --yes --json` and `destroy --yes --json` approve the initial plan
and report completed changes. Use [saved approvals](approvals.md) when
you need to bind permission to a particular review.

On failure, commands with `--json` write a diagnostic to stderr.
`error.kind` identifies a usage, launcher, or runtime error. Runtime
errors include the message and the operations that led to it in `context`.
`cargo spelter check --json` lists the targets that passed in `checked`.
Compiler diagnostics include a `compiler` object with the target, Rust error
code and positions. If Cargo fails before reporting a compiler error,
run without `--json` for its output. External tools can also write plain
text to stderr. Read command results from stdout and always check the exit
code. For example,
a policy refusal can include [details on stdout](approvals.md).

### Inspecting providers and state

Linked crates register resource types with `manages!` and can add authentication
checks, commands, dev services and state stores with [`contribute!`](../crates/spelter/src/contributions.rs).
Inspect them without running the stack program. The last two commands
contact the selected AWS account.

```sh
cargo run --locked -p notes -- providers
cargo run --locked -p files --features postgres -- state backends
cargo run --locked -p notes -- auth profiles aws
cargo run --locked -p notes -- --profile sandbox auth status aws
cargo run --locked -p notes -- --profile sandbox list AWS.S3.Bucket --where /tags/team=notes
```

`auth status NAME` asks the linked provider to check the default client's
identity without connecting to state or running the stack program.
An env file cannot select a profile. See [AWS](aws.md#deploy-to-a-dedicated-account),
[Kubernetes](kubernetes.md#target-an-existing-cluster) and [Cloudflare](cloudflare.md#check-a-token)
for provider-specific settings.

`list TYPE --provider NAME` selects a configured provider. Listings include
unmanaged objects. Use `--where name=value` or a JSON pointer such as
`--where /tags/team=notes` to match public scalar attributes. Matches must
satisfy every filter. `--limit N` caps the displayed results after the
provider has listed the objects. Use `state ls` for the stage's
records and `state show ID` to inspect one. `state delete ID --yes`
forgets an unprotected resource with no dependents or unfinished work.
It leaves the object and stack outputs in place.

A refused row is the one exception. Its record cannot be used to finish a
deploy safely. Run `cargo spelter state list --stage prod` and save a copy
with `cargo spelter state export --stage prod > recovery.json`. Both report
refused rows on standard error. Prefer a trusted backup. If you choose to
give up management instead, run `cargo spelter state delete ID --stage prod`
for the refused row. Check every current and retired object. Revoke any
old credential that is still live. The command leaves the objects alone,
even if protected, unfinished or in use. The next plan shows a create
for a resource that is still declared.

If a consumer refers to a missing generator, the plan refuses the consumer
too. Forget each named consumer with `cargo spelter state delete ID --stage prod`,
then run `cargo spelter deploy --adopt --stage prod`. Check every proposed
transfer. The plan shows the new secret. A consumer's create may turn out
to be taking back its existing object only after the generator exists.
Deploy asks before taking it back. With `--yes` it stops there. Review
the adoption in the next plan and run the deploy once more.

A damaged or unauthenticated archive needs a complete trusted backup.
Deleting rows cannot repair it. With a configured source, protection
inspection also authenticates the archive. For a protected stage with
missing dependencies, inspection consults the declaration to identify
missing generators. If the declaration fails, inspection reports that
it could not check those references.

### Read application logs

Use the logical ID that `state ls` prints. The CLI checks the recorded
destination and ownership of each source before it reads any log lines.
`logs` reads deployed state without evaluating a new declaration.

```sh
cargo spelter logs --stage demo -r Api --since 30m --limit 20 --json
cargo spelter logs --stage demo --resource 'redirect' --tail
```

History returns the latest 100 lines by default, ordered by time across
sources. `--tail` starts at the current time and follows arrivals. Use
`--since` for a duration or an RFC 3339 timestamp with an offset.
`--limit` caps the combined count. Repeat `-r` or supply comma-separated
IDs. JSON history is an array. A JSON tail prints one object per line.
The messages come from application logs and may contain sensitive data.
See the limits for [Lambda](aws.md#lambda-logs), [Workers](cloudflare.md#logs),
and [Kubernetes](kubernetes.md#workload-logs).

### Moving state

Local files are the default. For shared state pass
`spelter_postgres::PostgresState::connect(config, tls).await?` to
`Stack::state` before building the app. Each active stage holds a PostgreSQL
session lock. Use direct connections or session pooling.

Stop deployments before moving a stage. When both stores are linked, the
CLI locks both stages, copies and verifies the snapshot, then clears the
source. On Unix, the `files` example can use an absolute socket directory
in `SPELTER_POSTGRES_SOCKET`. The process variable `SPELTER_POSTGRES_DATABASE`
defaults to `postgres`.

```sh
cargo run --locked -p files --features postgres -- state migrate --stage demo --to postgres --yes
cargo run --locked -p files --features postgres -- --backend postgres plan --stage demo
```

`--backend` lasts for one invocation. Keep selecting the destination or
change the stack's configured store. If interrupted after the copy,
repeat the original migration before deploying. A different snapshot at
the destination blocks the transfer.

You can also export from the old store, then configure the same program
to use the empty destination. Import only trusted snapshots. These commands
operate on state without changing the cloud.

```sh
cargo run -- state export --stage demo > stage.json
# Switch the configured store here.
cargo run -- state import stage.json --stage demo --yes
cargo run -- plan --stage demo
```

Keep the archive private. It contains resource metadata, public values and
any encrypted attribute records, fingerprints and wrapped key. Resume deployments from a single store.

Local state stores each resource in a separate file. IDs such as `A_/B`,
`A/_B` and `A___B` are distinct. Spelter uses a digest for ambiguous or
overlong filenames. The next writer moves an old ambiguous file using the
ID recorded inside it. If two IDs previously overwrote one file, restore
the missing row from a backup before deploying.

## Coming from Alchemy

| Alchemy | spelter |
| --- | --- |
| `alchemy.run.ts` exporting `Alchemy.Stack(...)` | `fn main() -> App` returning `Stack::new(...).program(...)` |
| `export const Photos = S3.Bucket("Photos")` | `declare! { pub Photos: s3::Bucket = s3::Bucket::new("Photos"); }` |
| `yield* S3.Bucket("Logs", { ... })` | `cx.add(s3::Bucket::new("Logs").tags(...))` |
| `Output.map`, `Output.interpolate` | `output.map(...)`, `interpolate!(...)` |
| `yield* AWS.S3.GetObject(Photos)` in the constructor | A field `photos: s3::GetObject<Photos>` |
| A binding's contract and its implementation Layer | One `impl Bindings<Host>` with `grant` and `connect` |
| A Layer that owns its resources | A struct that derives `Bindings`, used as a field; a trait when there is more than one way to provide it |
| Constructor Effect returning `{ fetch }` | `.handler(serve)` with `async fn serve(deps: &ApiDeps, request: lambda::Request)`; the event type chooses the trigger |
| `RuntimeContext` marks what only works inside a handler | The host connects the handler's bindings at startup. A deployment client uses the caller's credentials |
| A missing provider is a type error | Each resource type names its provider |
| `RemovalPolicy.protect()`, `RemovalPolicy.retain()` | `.protect()`, `.retain()` |
| `adopt(true)`, `adopt(false)` | `.adopt()`, `.adopt_if(false)` |
| `Config.Redacted("API_KEY")` bound as a secret | `secret! { pub ApiKey = "API_KEY"; }` and a `SecretValue<ApiKey>` field |
| `Config.string("TITLE")` bound as a plain value | `vars! { pub Title: String = "Notes"; }` and a `Var<Title>` field |
| Secrets in state are encrypted if you configure it | A stage key protects supplied fingerprints and generated attributes |
| The bundler ships the same file to the function | Cargo builds the same program for the function, without the deployer |
| `alchemy deploy --stage prod` | [`cargo spelter deploy --stage prod`](#run-a-stack-from-the-app) or `cargo run -- deploy --stage prod` |

## Testing

Use `app.test()` from an async Rust test. The shared stage defaults to
`SPELTER_TEST_STAGE` or `test_$USER`. Use `.stage("pr-42")` to override it.
Call `.deploy().await?` and `.destroy().await?` to manage that shared stage
across checks. For an isolated copy with automatic teardown, use `.run()`.

```rust,ignore
app.test().local().run(|deployment| async move {
    let name = deployment.output::<String>("bucket")?;
    assert!(!name.is_empty());
    Ok(())
}).await?;
```

Each run appends a random suffix to the stage name. The harness attempts
cleanup after success, an error or an unwinding panic. Killing the process
or cancelling its future can leave a stage behind. Protection and retention
policies still apply. Use `.local()` with a stack that registers local
providers. The default uses the same providers as a normal deploy.
