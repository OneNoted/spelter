<img src="assets/icon.svg" width="64" height="64" alt="">

# spelter

Infrastructure as Rust. spelter brings the idea behind
[Alchemy](https://alchemy.run) to Rust: your infrastructure and the Rust code
that runs on it are one program, type-checked together and deployed together.

```rust
use spelter::prelude::*;
use spelter_aws::lambda::{self, Body, Request, Response};
use spelter_aws::s3;

spelter::declare! {
    /// Where notes are stored.
    pub Notes: s3::Bucket = s3::Bucket::new("Notes");
}

spelter::secret! {
    /// Whoever sends this token may write notes.
    pub WriteToken = "NOTES_WRITE_TOKEN";
}

/// Everything the API is given. The function's role may do what these
/// fields say and nothing else.
#[derive(Bindings)]
pub struct Api {
    read: s3::GetObject<Notes>,
    write: s3::PutObject<Notes>,
    token: lambda::SecretValue<WriteToken>,
}

/// Runs once per request, inside Lambda.
async fn serve(api: &Api, request: Request) -> Result<Response<Body>, lambda::Error> {
    let name = request.uri().path().trim_start_matches('/');
    match api.read.get_string(name).await? {
        Some(note) => Ok(Response::new(note.into())),
        None => Ok(Response::builder().status(404).body("no such note".into())?),
    }
}

pub fn api() -> lambda::Function<Api> {
    lambda::Function::new("Api").url(true).http(serve)
}
```

That is the whole backend. The `Api` struct is read twice. When you deploy,
its fields say what the function needs: the bucket to create, what the
function's role must allow, where the secret goes. Inside Lambda it is built,
one client per field, and passed to `serve`. Nobody writes a policy, an
environment variable or a client.

The stack is the same crate's `main`:

```rust
fn main() -> std::process::ExitCode {
    Stack::new("notes")
        .program(|cx| async move {
            let api = cx.add(notes::api());
            let bucket = cx.add(notes::Notes);
            Ok(outputs! { url: api.url, bucket: bucket.name })
        })
        .main()
}
```

Here is an abbreviated deploy to a local AWS emulator. The complete plan
also prints the function settings, build digest and permission statements.

```console
$ cargo run -p notes -- deploy --stage demo --yes
notes stage demo
Plan: 2 to create

+ Notes (AWS.S3.Bucket)
    target "notes-notes-demo-adnrbe36pyt4"
    …
+ Api (AWS.Lambda.Function)
    …
    + may read Notes
      …
    + is given token (AWS.Lambda.Secret)
    + may write to Notes
      …

✓ Notes (AWS.S3.Bucket) created 0.1s
✓ Api (AWS.Lambda.Function) created 0.9s
{
  "bucket": "notes-notes-demo-adnrbe36pyt4",
  "url": "https://127.0.0.1:46627/_aws/lambda-url/…/"
}
```

The plan says what each function may do, in words. The program that deploys
is the program Lambda runs: deploying builds it again for Lambda's Linux,
without the parts only a deploy needs, and uploads that.

## What the compiler checks

Each of these is a mistake that does not compile. Every row is a test: a
small program under `tests/ui` with the error the compiler must give.

| Mistake | The error (paths shortened) |
| --- | --- |
| Declaring a function that has no handler | `` `NoHandler` is not something a `Function` can be given `` |
| A handler whose first parameter is not a set of bindings | `` `Settings` is not something a `Function` can be given `` |
| Calling an operation that was not granted, such as `put` on a `GetObject` | ``no method named `put` found for struct `GetObject<B>` `` |
| [Calling a typed Lambda method with the wrong argument or result type](crates/spelter-aws/tests/ui/rpc_signature.rs) | ``expected `String`, found integer`` or ``expected `bool`, found `String` `` |
| Granting something no code uses, with `#![deny(dead_code)]` | ``field `uploads` is never read`` |
| Printing a secret | `` `spelter::Secret` doesn't implement `std::fmt::Display` `` |
| Writing a secret out as JSON | ``the trait bound `spelter::Secret: serde::Serialize` is not satisfied`` |
| Passing a secret to a prop that holds an ordinary value | ``the trait bound `Input<String>: From<Secret>` is not satisfied`` |
| A provider reading a secret while it plans or deletes | ``no field `token` on type `&WidgetProps` `` |
| A resource type its provider does not list | `` `Pencil` is not in the list of resource types its provider manages `` |

Two more hold by construction and need no error.

- **Planning a function records its grants.** The handler receives its
  clients at startup. After a deploy, `Aws::client` can also connect to a
  resource from your machine using your own AWS credentials.
- **Each declared resource names its provider.** The stack builds it from
  the environment. If you remove the last declaration of a type, keep its
  provider available through `Stack::provide` until cleanup finishes.

## A plan is a promise

A deploy does what its plan shows.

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
It reports missing values together before applying changes.

- Supplied inputs and stack outputs keep only salted fingerprints in state.
  A rotation appears as `<secret> → <secret>` in the plan.
- A Lambda `SecretValue` uses an encrypted Parameter Store parameter.
  The role grants access to that parameter. The handler fetches the value
  once per cold start.
- A `Secret` redacts debug output and cannot be serialized or displayed.
  Access the value explicitly with `.expose()`. Providers receive the
  contents of secret props only during apply.

For a password **generated by a provider**, use a direct `Secret<T>` or
`Option<Secret<T>>` field on a `#[spelter::attrs]` struct. Configure the
stack with `.state_key(Secret::new(key_bytes))`. Keep the random 32-byte key
outside the repository and the state store. Supply the same key on each
deploy and when restoring a snapshot. Spelter encrypts the attribute record
with AES-256-GCM and binds it to the stack, stage and resource instance.
The public attributes stay redacted. Losing the key prevents recovery.
See the [copy, rename and tamper tests](crates/spelter/tests/encrypted.rs).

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
can run again. [Command and build examples](crates/spelter/tests/actions.rs)
show how to include file contents and verify the resulting artifact.

Use `plan --json` for a machine-readable review. Inspect `target` for known
physical addresses, `props` for new or changed inputs and `grants[].allow`
for the statements bindings request. The provider may add its own baseline
permissions. The JSON omits executable work and secret values. A separate
`deploy` invocation plans again.

Both plan and deploy accept `--adopt` and `--force`. Run `drift --json` to
compare observed attributes with the deployed state. Exit 2 means drift,
3 means an interrupted deploy and 1 means the check failed. `drift --repair`
uses the last deployed inputs, checks ownership and leaves stack outputs
alone. It skips actions and private generators. Use `deploy` to supply
missing secrets, recompute mapped outputs or finish interrupted work.

### Inspecting providers and state

Linked crates register resource types with `manages!` and can add commands,
dev services and state stores with [`contribute!`](crates/spelter/src/contributions.rs).
Inspect them without running the stack program. The last two commands
contact the selected AWS account.

```sh
cargo run --locked -p notes -- providers
cargo run --locked -p files --features postgres -- state backends
cargo run --locked -p notes -- --profile sandbox provider aws whoami
cargo run --locked -p notes -- --profile sandbox list AWS.S3.Bucket
```

`--profile` selects an existing AWS profile for the default provider.
It takes precedence over the process's `SPELTER_PROFILE`, followed by the
SDK's normal configuration. An env file cannot select a profile.
`list TYPE` includes unmanaged objects. Use `state ls` for the stage's
records and `state show ID` to inspect one. `state delete ID --yes`
forgets an unprotected resource with no dependents or unfinished work.
It leaves the object and stack outputs in place.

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
any encrypted attribute records. Resume deployments from a single store.

Local state stores each resource in a separate file. IDs such as `A_/B`,
`A/_B` and `A___B` are distinct. Spelter uses a digest for ambiguous or
overlong filenames. The next writer moves an old ambiguous file using the
ID recorded inside it. If two IDs previously overwrote one file, restore
the missing row from a backup before deploying.

## Status

Early. The [Alchemy parity checklist](docs/parity.md) links the Rust tests
to the upstream behaviours they cover and tracks the remaining work.

| Works | How it was checked |
| --- | --- |
| Plans, dependency order, replacement, recovery, adoption, removal policies, stages, sealed secrets, retries and locking | [Lifecycle tests](crates/spelter-engine/tests/lifecycle.rs) driven by documents against an in-memory cloud |
| Retry and rollback after interrupted deployments | [Simulation](crates/spelter-engine/tests/simulation.rs) across engine, cloud and user-selected names, including stalls and lost replies |
| Typed props, outputs, secrets, resources as types, scoped bindings and services | [Stacks](crates/spelter/tests/stack.rs), [functions](crates/spelter/tests/functions.rs) and [notes scopes](examples/notes/tests/scopes.rs) |
| The compile-time guarantees above | [Core](crates/spelter/tests/ui) and [AWS](crates/spelter-aws/tests/ui) programs that must fail to compile |
| S3 and Lambda lifecycles, execution roles, function URLs and Parameter Store | [Emulator tests](examples/notes/tests/emulator.rs) and a [live deployment](scripts/verify-aws) in `eu-north-1` |
| Deployed Notes API | [HTTP checks](scripts/notes-check) verified binary readback, rejected unauthorized writes and confirmed the previous token stopped working after rotation |
| Lambda calls, SQS subscriptions and partial retries | [Local Jobs tests](examples/jobs/tests/queue.rs) check mixed batches and queue drain. The [live AWS check](scripts/verify-aws) matched both message IDs in CloudWatch and saw the failed job succeed on its second delivery |
| Workers, service bindings, KV and queue delivery | [Two Rust Workers](examples/edge) running together in local Wrangler |
| Deployed Rust Worker, static assets and custom domain | [Sharing](https://github.com/notes-supply/sharing-is-caring/blob/main/spelter.rs) on Cloudflare. [Provider tests](crates/spelter-cloudflare/src/remote/tests.rs) cover lost replies and ownership changes |
| Shared state and migration | [Separate PostgreSQL sessions](crates/spelter-postgres/tests/shared.rs) test locking and rollback. [CLI tests](examples/files/tests/cli.rs) move a stage between stores |

### Remaining gaps

The live AWS checks compare inline grants and exercise the allowed operations.
Testing denied AWS calls under each execution role remains open.
The Cloudflare provider deploys Rust Workers and exact custom domains.
KV, queues and Worker-to-Worker service bindings still use local Wrangler.

The engine can [replace and repair peers](crates/spelter-engine/tests/cycles.rs)
in cycles that use stable peer attributes, including references in resource
properties. External inputs can arrive during deployment. A cycle that needs
a value produced by applying one of its own peers still fails at plan time.
A local Lambda runs one request at a time. The caller observes a deadline,
but a timeout cannot interrupt code in a separate process.
Profile creation, external secret services, remote log streaming and hosted
per-PR previews remain open.

Lambda plans build the function. Direct uploads must fit the 50 MB limit
and `.spelter/artifacts` retains builds. The [upstream inventory](docs/provider-inventory.md)
shows the wider provider surface. Most services, workflows, domain modelling
and AI APIs remain unimplemented.

## Try it

**Without an account.** The `files` example is a provider written from
scratch that manages files on disk:

```sh
cargo run -p files -- deploy
cargo run -p files -- destroy
```

**With an AWS emulator.** Install [AWS Emulator](https://docs.aws.amazon.com/emulator/latest/userguide/getting-started-linux.html)
or point `AWS_EMULATOR_BIN` at its executable. Start the regular application
binary with a token for the local notes API.

```sh
NOTES_WRITE_TOKEN=local-notes cargo run --locked -p notes -- dev Api
```

The [AWS dev service](crates/spelter-aws/src/emulator.rs) starts a private
emulator, deploys to temporary state and serves the [Rust HTTP handler](examples/notes/src/lib.rs)
on `127.0.0.1:8787`. It waits for the function's first runtime poll before
reporting readiness. Pass `--port 0` for a free port. To reload on Rust and
Cargo changes, run `scripts/aws-local --watch` instead. Notes survive
restarts until the launcher exits. In a second shell, try

```sh
curl -X PUT -H "Authorization: Bearer ${NOTES_WRITE_TOKEN:-local-notes}" \
  --data 'milk' http://127.0.0.1:8787/shopping
curl http://127.0.0.1:8787/shopping
```

Run `scripts/aws-local --stage preview_42 --check` to exercise the API on a
free port and stop. You can also give the emulator to a command or test
suite. The provider sets the child's SDK configuration, certificate and
state directory. The parent's environment stays unchanged.

```sh
cargo run --locked -p notes -- dev -- cargo run --locked -p notes -- provider aws whoami
cargo run --locked -p jobs -- dev -- cargo test --locked -p jobs --test queue -- --include-ignored
```

If multiple providers supply a dev service, select one with `--provider aws`.
The HTTP server rejects explicit remote resources. Use `--local deploy`
with configured local providers for a mixed deployment. Commands passed
after `--` run normally and can access anything available to that process.

**With several Lambda functions.** Start the [jobs example](examples/jobs/src/lib.rs).

```sh
cargo run --locked -p jobs -- dev Submit
```

In a second shell, send a job.

```sh
curl -i --data 'first' http://127.0.0.1:8787/
```

`Submit` calls `Publish`, which sends the message to SQS. The HTTP response
is `202` with the message ID. Look for that ID in the `[Consume]` log.
Only `Publish` gets the send grant. To call another Lambda from your own
handler, enable the `invoke` feature on `spelter-aws` and bind
[`InvokeFunction<F>`](crates/spelter-aws/src/lambda/invoke.rs) to its declaration.

[Jobs](examples/jobs/src/lib.rs) gives callers and the handler a shared
request and response type.

```rust
lambda::rpc! {
    pub Publish: sqs::SendMessage<Jobs> = publish(Job) -> String;
}
```

A client bound to `Publish` can call `publisher.call(job).await?` and get a
`String` back. The HTTP handler accepts any `EventSink<Job, Receipt = String>`.
Choose `InvokeFunction<Publish>` to go through the publisher, or
`SendMessage<Jobs>` to send directly. The [two plans](examples/jobs/tests/calls.rs)
give the handler different permissions. `QueueEventSource::pipe` forwards
JSON records to a sink and retries only failed deliveries or invalid bodies.

`dev` starts every function and gives each public function URL a local
listener. Naming a function also exposes that handler locally on the
requested port. Other listeners get free ports. Subscription handlers
receive messages from the emulator. Failed messages become available
again after the queue's visibility timeout.

**With local Workers.** In [Edge Notes](examples/edge), the gateway
forwards requests to an API. Only the API has KV and queue bindings.
Each Worker gets its own Wasm module.

```rust
// Gateway
#[derive(spelter_worker::Worker)]
pub struct Gateway {
    #[binding(service = edge_api::Api)]
    pub api: spelter_worker::Service,
}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Gateway {
    async fn fetch(&self, req: worker::Request, _: worker::Context) -> worker::Result<worker::Response> {
        self.api.fetch_request(req).await
    }
}
```

```rust
// API
use spelter_worker::{Kv, Queue, Worker};

#[derive(Worker)]
pub struct Api {
    pub notes: Kv,
    pub receipts: Kv,
    #[binding(consumer)]
    pub changes: Queue<Change>,
}
```

The [API handler](examples/edge/api/src/lib.rs) calls
`self.changes.send(Change { key }).await?`. Its `Consume<Change>` implementation
writes a receipt and acknowledges the message. The [entry point](examples/edge/src/main.rs)
selects the root with `Wrangler::app::<Gateway>("edge-notes")`.
Spelter follows the service references, builds both Workers and supplies
their bindings to local Wrangler.

Install Wrangler and `worker-build` 0.9, then run

```sh
rustup target add wasm32-unknown-unknown
cargo run --locked -p edge-notes -- dev --port 8788
```

At `http://127.0.0.1:8788`, `PUT /shopping` stores a note. Once the queue
consumer runs, `GET /processed/shopping` returns `yes`. On Rust edits,
`dev` rebuilds the native stack and the Wasm handlers. It keeps the old
handler running through compilation and restarts Wrangler on the same
port if the checked configuration changes. A failed build leaves the
previous handler available. The built-in dev build has its own output
directory under `target/spelter`.

For tests, `dev -- COMMAND` chooses a free port, sets `SPELTER_URL`
and `SPELTER_STAGE`, and stops Wrangler when the command exits.
`dev --prepare` writes local configurations and prints their paths as
a JSON array, with the public Worker first. `dev --prepare Api` selects
the API as the entry point. Run `scripts/edge-local --test` for the whole
round trip.

**On Cloudflare.** In [Sharing](https://github.com/notes-supply/sharing-is-caring/blob/main/src/edge.rs),
the [X preview code](https://github.com/notes-supply/sharing-is-caring/blob/main/src/providers/x.rs)
owns the setting it uses. The same Rust types supply the deployment values
and receive the decoded bindings on each request.

```rust
// src/providers/x.rs
#[derive(Default, spelter_worker::WorkerBindings)]
pub struct X {
    pub fxtwitter_counts: bool,
}

// src/edge.rs
#[derive(Default, spelter_worker::Worker)]
pub struct Sharing {
    #[binding(flatten)]
    pub x: X,
}
```

`Sharing` implements `Fetch`. Its `site` method passes `self` to
`Website::new(stack, domain, self)`, selects the browser Wasm build, assets
and limits. The [stack entry point](https://github.com/notes-supply/sharing-is-caring/blob/main/spelter.rs)
only selects the app, destination and state.

```rust
use sharing_is_caring::Sharing;
use spelter_cloudflare::Website;

fn main() -> Website {
    Sharing::default()
        .site("sharing-is-caring", "sharing.sh")
        .state_d1("spelter-sharing-is-caring")
}
```

`cargo spelter dev` serves the site locally without D1 or Cloudflare
credentials. Only `prod` attaches the hostname. Deploying a preview
creates a separate Worker. The [Cargo manifest](https://github.com/notes-supply/sharing-is-caring/blob/main/Cargo.toml)
keeps the deployment provider out of the Wasm build.

Text, numbers and booleans are public. Use `spelter_worker::Secret` for a
Secrets Store reference. KV, D1, R2, queue and service references can
select existing resources for a direct deployment. Remote provisioning
for the local example's service graph is still open.

`cargo spelter build --stage prod --out release` runs `worker-build` and
the optional browser build, then compares the native binding declaration
with the contract embedded in the final Wasm. Missing, extra or mistyped
bindings stop the build. The new directory contains the module pair,
assets, public settings and digests. Rebuild older releases for format 2.

The [protected publisher](crates/spelter-cloudflare/proof) checks the
release and the locked production plan with Lean 4. It can update the
existing Worker with public settings while leaving the domain unchanged.
It refuses new resource access. Direct deployments use the regular
Spelter approval path. See [shared D1 state and GitHub deployment](state-worker)
for setup and recovery.

Compare live code and assets with [scripts/verify-worker](scripts/verify-worker).
Its default is byte-for-byte equality. For zones with automatic
[Web Analytics](https://developers.cloudflare.com/web-analytics/get-started/),
`--web-analytics` allows a single Cloudflare beacon before `</body>`.
The verifier still compares every original HTML byte. Use `--assets-only`
for a public check without Cloudflare credentials.

**On AWS.** The `notes` example is a fuller version of the program above:
`PUT` stores a note if the request carries the write token. It needs AWS
credentials (`AWS_PROFILE`, SSO, or environment variables), a region, a
write token, and a tool to build for Lambda's Linux:
[Cargo Lambda](https://www.cargo-lambda.info), or `cargo-zigbuild` with zig.

```sh
echo 'NOTES_WRITE_TOKEN="pick something long"' >> .env
cargo run -p notes -- plan      # builds the function, changes nothing
cargo run -p notes -- deploy
```

To run the same HTTP checks against this stage, export `NOTES_WRITE_TOKEN`
and run `scripts/notes-check "$NOTES_URL"` with the deployed HTTPS URL.
This writes one new note under a random key. Run `cargo run -p notes -- destroy`
to remove the demo stage and its notes.

To test **both examples in a disposable AWS stage**, use a dedicated test
profile and an explicit region. This creates billable resources and a public
Notes URL. Jobs stays private. The runner rotates a random write token,
checks the old token is rejected, invokes Jobs and waits for the consumer's
retry in CloudWatch. It destroys the stage on exit and checks the AWS APIs
for leftover resources. Allow several minutes for the queue visibility timeout.

```sh
scripts/verify-aws --profile my-test-profile --region eu-north-1
```

If interrupted during cleanup, keep the printed `verify_…` stage and the
matching `.spelter/<stage>` directory. To resume, set `AWS_PROFILE`,
`AWS_REGION`, `SPELTER_STAGE` and `SPELTER_DIR` to those same values and
run `cargo run --locked -p <example> -- destroy` for the interrupted example.

Every program has `deploy`, `plan`, `drift`, `destroy`, `outputs`, `document`,
`state`, `list` and `providers`. Linked providers supply the implementations
of `dev` and `provider` commands. Without a terminal, `deploy` and `destroy`
require `--yes`.

**Stage selection changed.** The CLI uses `--stage`, then `SPELTER_STAGE`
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

**Bindings use the function's scope.** Adding `notes::api()` in scopes
`Alice` and `Bob` gives each its own bucket, `Alice/Notes` and `Bob/Notes`.
To share a bucket, bind its handle explicitly.

```rust
let shared = cx.add(notes::Notes);
let public = cx.bind::<notes::Notes>(&shared);
public.scope("Alice").add(notes::api());
public.scope("Bob").add(notes::api());
```

**Upgrading a nested application** requires checking the plan. Earlier
versions implicitly used the root bucket. Keep the original root declaration
and bind it as above if you want to keep sharing. Otherwise the old bucket
can appear as a deletion. Binding a handle does not move data.

**A capability is ordinary code.** Both halves are one `impl`. This is
`s3::GetObject`, shortened:

```rust
impl<B: Declare<Resource = Bucket> + Default + 'static> Bindings<lambda::Function> for GetObject<B> {
    /// What the client needs at run time: the bucket's name.
    type Wiring = String;

    /// While the stack is planned: what to allow, and what to pass on.
    fn grant(cx: &Scope) -> Result<Grant<lambda::Function, String>> {
        let bucket = cx.resolve::<B>();
        Ok(Grant::new("AWS.S3.GetObject", &bucket.name)
            .may("read", &bucket)
            .allow(Statement::allow(["s3:GetObject"], [interpolate!("{}/*", bucket.arn)])))
    }

    /// Inside the function: the same value comes back.
    async fn connect(bucket: String, env: &lambda::Env) -> Result<Self> {
        Ok(GetObject::new(env, bucket))
    }
}
```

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
  the resource under another policy first. A policy-only deploy can show
  no infrastructure changes and still persist the new policy.
- `.retain()` leaves the physical object behind when the stack forgets it.
  `.destroy()` selects normal deletion. `.protect_if(false)` preserves the
  previous choice, and `.retain_if(false)` selects deletion.
- `.adopt()` allows a takeover for this resource. A known target is checked
  during planning and again before creation or replacement. If a name only
  resolves during deployment, its dependencies may already have run.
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

## Anything with an API

The [files provider](examples/files/src/main.rs) defines props, attributes
and the operations that manage a file.

```rust
#[spelter::resource("Example.File", attrs = FileAttrs, provider = Files)]
pub struct File {
    /// Changing the path replaces the file.
    #[prop(required, immutable)]
    pub path: String,
    pub content: String,
}

#[spelter::attrs]
pub struct FileAttrs {
    pub path: String,
    pub bytes: u64,
    #[serde(default)]
    pub sha256: String,
}

/// A real provider would hold an API client.
#[derive(Clone, Default)]
pub struct Files;

spelter::manages!(Files: File);

impl Provider<File> for Files {
    fn physical_key(&self, _: spelter::Identity<'_>, props: &FileProps) -> Result<String> {
        Ok(std::path::absolute(&props.path)?.to_string_lossy().into_owned())
    }

    /// Check whether it exists and who owns it.
    async fn observe(&self, request: Observe<'_, File>) -> Result<Option<Found<FileAttrs>>> {
        // ...
    }

    /// Called for creates and updates alike. Look at what exists, then
    /// change only what differs. It must be safe to run twice.
    async fn apply(&self, request: Apply<'_, File>) -> Result<FileAttrs> {
        let path = Path::new(&request.props.path);
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let existing = std::fs::read_to_string(path).ok();
        if existing.as_deref() != Some(request.props.content.as_str()) {
            std::fs::write(path, request.props.content.as_bytes())?;
        }
        attrs(request.props)
    }

    /// A file that is already gone counts as deleted.
    async fn delete(&self, request: Delete<'_, File>) -> Result<()> {
        match std::fs::remove_file(&request.props.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}
```

You write the props as the provider reads them: plain values.
`#[spelter::resource]` turns the struct into what a program declares,
`File::new(id, path).content(...)`, where every prop also accepts an output
of another resource, and into `FileProps`, what the provider is handed with
every value filled in. `#[prop(immutable)]` is all it takes for a change to
replace the resource instead of updating it.

If a user can choose a physical address, implement `physical_key` with the
same naming rules as `observe`, `apply` and `delete`. The default key is
the instance ID. Ownership is a separate check. An untagged file created
just before a crash may require explicit adoption because the file provider
has no record linking it to this stack.

A provider can also implement `plan`, to say what applying will do before
doing it. The more it says, the more a plan can promise.

A failure has a kind. A provider that returns `Error::not_ready(...)` is
tried again after a pause; one that reports a missing thing while deleting
has succeeded.

## Coming from Alchemy

| Alchemy | spelter |
| --- | --- |
| `alchemy.run.ts` exporting `Alchemy.Stack(...)` | A binary whose `main` is `Stack::new(...).program(...).main()` |
| `export const Photos = S3.Bucket("Photos")` | `declare! { pub Photos: s3::Bucket = s3::Bucket::new("Photos"); }` |
| `yield* S3.Bucket("Logs", { ... })` | `cx.add(s3::Bucket::new("Logs").tags(...))` |
| `Output.map`, `Output.interpolate` | `output.map(...)`, `interpolate!(...)` |
| `yield* AWS.S3.GetObject(Photos)` in the constructor | A field `photos: s3::GetObject<Photos>` |
| A binding's contract and its implementation Layer | One `impl Bindings<Host>` with `grant` and `connect` |
| A Layer that owns its resources | A struct that derives `Bindings`, used as a field; a trait when there is more than one way to provide it |
| Constructor Effect returning `{ fetch }` | `.http(serve)` with `async fn serve(api: &Api, request)` |
| `RuntimeContext` marks what only works inside a handler | The host connects the handler's bindings at startup. A deployment client uses the caller's credentials |
| A missing provider is a type error | Each resource type names its provider |
| `RemovalPolicy.protect()`, `RemovalPolicy.retain()` | `.protect()`, `.retain()` |
| `adopt(true)`, `adopt(false)` | `.adopt()`, `.adopt_if(false)` |
| `Config.Redacted("API_KEY")` bound as a secret | `secret! { pub ApiKey = "API_KEY"; }` and a `lambda::SecretValue<ApiKey>` field |
| Secrets in state are encrypted if you configure it | Supplied values are fingerprinted. Generated private attributes require a state key |
| The bundler ships the same file to the function | Cargo builds the same program for the function, without the deployer |
| `alchemy deploy --stage prod` | [`cargo spelter deploy --stage prod`](#run-a-stack-from-the-app) or `cargo run -- deploy --stage prod` |

## Run a stack from the app

Install the Cargo command once from this checkout.

```sh
cargo install --locked --path crates/cargo-spelter
```

In the app, put the resource declarations in ordinary Rust modules. Give
one entry point responsibility for selecting them, configuring providers
and state, and returning outputs. Choose one layout.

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
The [CLI tests](crates/cargo-spelter/tests/entry.rs) exercise both layouts.

The stack and build scripts run as your user. Review them before running
any command, including `document`. Ignore `target/` and `.spelter/` in Git.
Use the existing state for a deployed stage, via `SPELTER_DIR` or a shared
backend. A fresh checkout alone cannot establish ownership.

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

### Workspace checks

Run `scripts/check core` with Python 3 and Rust. It checks formatting,
Clippy, the workspace tests and each example's Lambda build separately.
Service tests are marked ignored in a regular Cargo run. Run
[`scripts/check`](scripts/check) for the full suite. [CI](.github/workflows/check.yml)
runs the same suites separately. All service checks use isolated local services.
The live AWS command above is opt-in.

| Command | Requirements and checks |
| --- | --- |
| `scripts/check postgres` | `initdb` and `pg_ctl` on PATH or in `PG_BIN`. Starts a temporary server on a private Unix socket for locking, rollback and CLI migration. |
| `scripts/check aws` | AWS Emulator on PATH or at `AWS_EMULATOR_BIN`. Exercises Notes and Jobs, including the HTTP listener, S3, SQS and Lambda calls. |
| `scripts/check lambda` | AWS Emulator, AWS CLI v2 and Cargo Lambda or cargo-zigbuild with Zig. Checks uploaded release packages, grants, updates, drift and teardown. On Linux x86-64 it runs both packaged binaries against the local runtime. |
| `scripts/check proof` | Lean 4.35.0 on PATH or installed with elan. Checks the [production policy](crates/spelter-cloudflare/proof), theorem dependencies, refusals and publisher against a simulated API. |
| `scripts/check edge` | Node.js 24, npm, Wrangler, `worker-build` and the Wasm target. Checks typed bindings, GitHub identity, conditional SQL, the gateway, KV, queue delivery, native and Wasm reload, drift and listener cleanup. |

The simulation prints a seed when it fails. Run one case again with
`SIM_SEED=<seed> cargo test -p spelter-engine --test simulation`.

The compile-fail tests compare compiler output word for word, so a compiler
upgrade can change them. Regenerate with `TRYBUILD=overwrite` and read the
diff.

`spelter_aws::lambda::testing::LocalLambda` is a small stand-in for the Lambda
runtime interface. A test can start your program as Lambda would and send it
events or HTTP requests. For several handlers, start a
[`LocalStack`](crates/spelter-aws/src/lambda/testing/session.rs) inside
`dev -- COMMAND`. Use `function(id)` to invoke a handler and `logs()` to
subscribe to tagged stdout and stderr. The [queue test](examples/jobs/tests/queue.rs)
follows both attempts of one job.

## Layout

| Path | What it is |
| --- | --- |
| `crates/spelter-core` | The stack document, values and errors, and the contracts around the engine: what it asks of a provider, of a program and of a state store |
| `crates/spelter-engine` | The engine: plans and applies a document. It knows no language and no cloud |
| `crates/spelter` | The Rust SDK: typed resources, outputs, bindings, secrets, the function runtime and the command line |
| `crates/cargo-spelter` | Project discovery and the `cargo spelter` launcher |
| `crates/spelter-macros` | `#[spelter::resource]`, `#[spelter::attrs]` and `#[derive(Bindings)]` |
| `crates/spelter-aws` | S3, Lambda, SQS, subscriptions and runtime bindings |
| `crates/spelter-cloudflare` | Local Wrangler configuration, Rust builds, Workers, assets, custom domains and D1 state |
| `crates/spelter-worker` | One typed environment for native deployments and Wasm handlers |
| `state-worker` | Stage-scoped access to state for GitHub Actions |
| `crates/spelter-postgres` | Shared state with stage locking |
| `examples/files` | A provider from scratch; runs without an account |
| `examples/notes` | A bucket, a Lambda function with a URL, and a secret |
| `examples/jobs` | HTTP entry point, Lambda publisher and SQS consumer |
| `examples/edge` | Workers, service binding, KV and a queue |
| [Provider inventory](docs/provider-inventory.md) | Source index produced by [the inventory script](scripts/alchemy_inventory.py) |
| [Parity checklist](docs/parity.md) | Tested Alchemy behaviours and the remaining work |
| `docs/foundation.md` | Why the foundation is shaped this way, what was measured, and what is left |
