# Rust Workers on Cloudflare

A Worker is declared in the stack like a Lambda function: a resource built
from plain `async fn` handlers. What a handler is given is a struct of
capabilities, and each field is both the binding Cloudflare gives the
script and the client the code uses. The provider creates what those
fields name. The same `main` is the deployer and, built to WebAssembly,
every Worker of the stack.

```rust
// src/lib.rs
use spelter::prelude::*;
use spelter_cloudflare::{kv, queues, worker::{Request, Response, Service, Worker}};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Change { key: String }

spelter::secret! {
    /// Whoever sends this token may write notes.
    pub WriteToken = "EDGE_WRITE_TOKEN";
}

vars! {
    /// The longest note the API keeps, in bytes.
    pub MaxNoteBytes: usize = 4096;
}

spelter::declare! {
    pub Notes: kv::Namespace = kv::Namespace::new("Notes");
    pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(fetch).handler(consume);
    pub Gateway: Worker<GatewayDeps> = Worker::new("Gateway").handler(gateway).public();
}

#[derive(Bindings)]
pub struct ApiDeps {
    notes: kv::Store<Notes>,
    changes: queues::Send<Changes>,
    max_note_bytes: Var<MaxNoteBytes>,
    token: SecretValue<WriteToken>,
}

#[derive(Bindings)]
pub struct GatewayDeps {
    api: Service<Api>,
}

async fn fetch(deps: &ApiDeps, request: Request) -> Result<Response> { /* ... */ }
async fn consume(deps: &ApiDeps, batch: queues::Batch<Changes>) -> Result<()> { /* ... */ }
async fn gateway(deps: &GatewayDeps, request: Request) -> Result<Response> {
    deps.api.fetch(request).await
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    // The API comes with the gateway, which names it.
    let gateway = cx.add(Gateway);
    Ok(outputs! { url: gateway.url })
}

// src/main.rs
fn main() -> App {
    Stack::new("edge-notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(edge_notes::stack)
}
```

The crate's `Cargo.toml` lists `spelter`, `spelter-cloudflare` and what its
own code uses. It has no `cfg`, no second `main`, no target tables, no
`crate-type` and no metadata table. [Edge Notes](../examples/edge) is this
program, with an R2 archive, a D1 history and a nightly schedule added;
[Triage](../examples/triage) is a Worker given Workers AI. Edge Notes reads
as [Notes on Lambda](aws.md#notes) does: the same token, the same variable,
the same handler signature.

A declared Worker takes the bare name, `Api`; the struct of what its
handlers are given is `ApiDeps`; a handler's first parameter is `deps`.

A type a capability names is declared where it is added, or at the root of
the stack when nothing adds it, by the same rule in the deployer and in the
running module (`Scope::settle`). So a Worker the program only names, as
`Api` above through `Service<Api>`, is deployed and finds its handlers.

## Handlers and triggers

The second argument of a handler chooses what starts the Worker:

| Event | Trigger | Returns |
| --- | --- | --- |
| `worker::Request` | HTTP: a service binding, a domain, or `workers.dev` | `Result<Response>` |
| `queues::Batch<Q>` | Messages from the queue `Q`. The Worker becomes its consumer | `Result<()>` |
| `cron::Tick` | The schedules given with `.cron("0 * * * *")` | `Result<()>` |

`Result` is `spelter::Result`, as on every host: `?` works on the SDK's
errors and on any `std::error::Error`, and `bail!` returns one with a
message.

A Worker has one handler per type of event and at least one; it can consume
several queues, one handler each. A second HTTP handler, a second handler
for one queue, a Worker with no handler, `.public()` without an HTTP
handler, `.cron()` without a scheduled handler, and consumer settings
without a queue handler do not compile. The
[compile-fail tests](../crates/spelter-cloudflare/tests/ui) hold the
messages.

A failed scheduled handler fails its run: the error rejects the promise
handed to `waitUntil`, which Cloudflare records as the run's status. A
failed queue handler has every message it did not acknowledge delivered
again; a failed HTTP handler answers 500.
`spelter_cloudflare::log!("{key} changed")` writes a line to the Worker's
log on Cloudflare and in Wrangler, and to standard error in a native test.
`println!` writes nowhere in a Worker.

### Queue consumers

A Worker whose handler takes `queues::Batch<Q>` declares the consumer of
`Q` beside itself, as `ApiChangesConsumer`: a resource that follows the
Worker's removal policy, adoption, local mode and renames. Right after the
queue's handler, `.batch_size(n)` (1 to 100), `.batch_window(seconds)` (0
to 60), `.max_retries(n)` (0 to 100), `.retry_delay(seconds)`,
`.max_concurrency(n)` (1 to 250) and `.dead_letter_queue::<D>()` set how
that queue is delivered, with the ranges Cloudflare's API takes.

A batch reads as it does on Lambda. `batch.process(|message| async move {
... Ok(()) })` hands each message to the closure, acknowledges it when the
closure succeeds, and retries it alone when the closure fails or the body
is not the queue's type. `batch.messages()` gives each message to handle by
hand, with `ack()` and `retry()`; the first of the two wins, as
[Cloudflare documents](https://developers.cloudflare.com/queues/configuration/batching-retries/).
When the handler returns `Ok`, every message it did not retry is
acknowledged.

A queue has one consumer. A program in which two Workers consume one
queue fails as soon as it has run, before anything is built, and names
both Workers and the queue. A renamed Worker keeps its consumer. A Worker
that takes a queue over from another names that Worker on its handler for
the queue, `.consumer_renamed_from("Old")`, and the consumer is moved to
the new script in place, so the queue always delivers. A deploy that finds
the queue delivering to another Worker of the stack says which, and which
of the two to write.

## Testing handlers

`Request` and `Response` are the `http` crate's types with a body a test
can build from bytes, and every capability has a form in memory with the
`testing` feature: `kv::Store::memory()`, `queues::Send::memory()` (read
back with `sent()`), `r2::Objects::memory()`, `d1::Sql::memory()` (SQLite,
the engine D1 runs), `vectorize::Vectors::memory(metric)` and
`Service::answering(|request| ...)`. A variable and a secret are built from
their value, `Var::new(4096)` and `SecretValue::new("token")`, with no
feature. A test builds a batch with `queues::Batch::new(messages)` and
reads back what the handler retried with `retried()` on a clone. A handler
then runs in an ordinary native test; see the tests in
[Edge Notes](../examples/edge/src/lib.rs) and
[Triage's test](../examples/triage/tests/route.rs). Lambda has the same
forms under the same names; see [Testing handlers](aws.md#testing-handlers).

The reference for these tests is local Wrangler, with the documented exceptions below.
The [parity Worker](../crates/spelter-cloudflare/parity/src/lib.rs) makes
one fixed list of calls through KV, R2, a queue, D1 and a service binding,
and its [differential test](../crates/spelter-cloudflare/parity/tests/differential.rs)
makes the same calls through the forms in memory. `scripts/check edge`
runs the list in local Wrangler, split across requests so both stores
can list more than one page. The test compares each value or the error's
kind and full message. For queue size refusals it checks both messages
separately. Local Wrangler gives a generic error, and memory explains
which limit was exceeded.

- [KV](https://developers.cloudflare.com/kv/api/write-key-value-pairs/)
  rejects empty keys, `.`, `..`, keys over 512 bytes and values over 25 MiB.
  [R2](https://developers.cloudflare.com/r2/platform/limits/) rejects keys
  over 1,024 bytes. Both lists follow cursors until complete, preserving
  the order across pages of up to 1,000 keys
  ([KV](https://developers.cloudflare.com/kv/api/list-keys/),
  [R2](https://developers.cloudflare.com/r2/api/workers/workers-api-reference/)).
- [Queues](https://developers.cloudflare.com/queues/platform/limits/) take
  up to 128,000 bytes per message including internal metadata. Memory
  reserves 100 bytes for metadata, leaving 127,900 bytes for the JSON
  of each message, including one sent in a batch. A batch takes 1 to
  100 messages and up to 256,000 bytes of JSON in total. The test compares bodies in order, then
  checks which messages came back for a second attempt.
  [The first acknowledgement or retry wins](https://developers.cloudflare.com/queues/configuration/batching-retries/),
  even if the handler subsequently returns an error.
- [D1](https://developers.cloudflare.com/d1/worker-api/#type-conversion)
  passes numbers through JavaScript in both directions. The largest safe
  integer is 2^53 − 1. A whole number outside the safe range reads as an
  `f64` and may have lost precision. Duplicate column names keep the last
  value at the first position. [D1 limits](https://developers.cloudflare.com/d1/platform/limits/)
  apply to each statement. SQLite in memory limits parameters to 100,
  statement text to 100,000 bytes, a string, BLOB or stored row to
  2,000,000 bytes, and tables and results to 100 columns.
  A multi-statement call binds parameters
  only on its last statement and rolls back all writes on failure.
- A service binding rejects a GET or HEAD request with a body. HEAD
  responses keep the status and headers and have no body. A handler
  error reaches the caller as a 500 with the body `INTERNAL SERVER ERROR`.
- Refusals preserve the service's message, including SQLite's error
  details and codes, without the JavaScript stack or build paths.

Vectorize is not on the list: local Wrangler has no Vectorize of its own,
and local development answers from [recorded calls](workers-ai.md#local-fixture-format).
Where Cloudflare's documentation and local Wrangler differ, the form in
memory follows the documentation, and the case is listed under
[Not yet verified on Cloudflare](#not-yet-verified-on-cloudflare).

Keep the path the starter wrote. With `--sdk bundled` it looks like this.

```toml
[dev-dependencies]
spelter-cloudflare = { path = "vendor/crates/spelter-cloudflare", features = ["testing"] }
tokio = { version = "1", features = ["macros", "rt"] }
```

## Capabilities

Each capability is one `impl Bindings<Worker>`: the binding the script gets,
shown in the plan, and the client. A binding is named after the declaration
it reaches, so `kv::Store<Notes>` is `NOTES`. A Cloudflare binding gives the
Worker the whole resource; the capability says so, and none pretends to be
narrower than the platform enforces.

| Field | Reaches | The Worker may | Client | In memory for tests |
| --- | --- | --- | --- | --- |
| `kv::Store<N>` | `kv::Namespace`, created | read and write every key | `get`, `put`, `delete`, `list` | `memory()` |
| `queues::Send<Q>` | `queues::Queue<T>`, created | send `T` | `send`, `send_batch` | `memory()`, `sent()` |
| `r2::Objects<B>` | `r2::Bucket`, created | read and write every object | `get`, `put`, `delete`, `list` | `memory()` |
| `d1::Sql<D>` | `d1::Database`, created | run any SQL | `execute`, `query`, `first` | `memory()`: SQLite |
| `vectorize::Vectors<I>` | `vectorize::Index`, created | query, insert, upsert and delete | typed client | `memory(metric)` |
| `worker::Service<W>` | another declared Worker with an HTTP handler | call it | `fetch` | `answering(f)` |
| `spelter::Var<V>` | a variable declared with `vars!` | read it; it is public | the value | `Var::new(value)` |
| `spelter::SecretValue<S>` | a secret declared with `secret!`, uploaded with the Worker | read its value | the value, as a `Secret` | `SecretValue::new(value)` |
| `secrets_store::Read<S>` | a Secrets Store secret someone else keeps, looked up | read its value at run time | `get` | none |
| `ai::Run` | Workers AI on the account | run any model, billed to the account | typed client | recorded calls |
| `ai::Search<S>` | an AI Search instance, looked up | search, chat and manage it | typed client | recorded calls |

`binding()` on KV, R2 and D1 gives workers-rs's own binding for what these
methods leave out, such as expiry or ranges; it is `None` in memory. A
service binding names the script of the Worker its type settles on, which
the permission report shows as `<Api.name>`. That Worker must
have an HTTP handler: one that has none is refused when the program has
run, before anything is planned, also when a scope binds another Worker.

## Variables and secrets

A program declares a variable once with `vars!` and a secret once with
`spelter::secret!`, and code reads them through `Var<V>` and
`SecretValue<S>` fields, as on Lambda. A Worker gets each as a binding
named after its declaration: `MaxNoteBytes` is `MAX_NOTE_BYTES` and
`WriteToken` is `WRITE_TOKEN`.

- A variable is a `plain_text` binding. The plan shows its value, and a
  new value is an update of the Worker. Anyone who can read the Worker's
  settings can read it.
- A secret's value is read from the deployer's environment or `.env` when
  the stack is deployed, under the name `secret!` gives it. It travels only
  in the upload, as a `secret_text` binding, the way
  `wrangler deploy --secrets-file` sends one (checked against Wrangler
  4.156's source) and as the
  [Worker upload reference](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/methods/update/)
  lists it. Cloudflare
  [hides its value](https://developers.cloudflare.com/workers/configuration/secrets/)
  in Wrangler and the dashboard. The plan, the permission report and state
  name the secret and never hold its value; the digest of the upload, which
  state and the script's annotation keep, names the secret's binding and
  not its value. A new value is an update that the plan shows as "is given
  a different token", and the deploy uploads it although nothing else
  changed. Wrangler sends `keep_bindings` for secrets so that a deploy never
  removes one; Spelter sends none, so by the reference a secret the program
  stops declaring is gone from the Worker. That last part is not yet
  verified on a live account.
- In local development the secret is in a `.dev.vars` file beside the
  Worker's generated configuration, where
  [local Wrangler reads secrets](https://developers.cloudflare.com/workers/configuration/secrets/#local-development-with-secrets),
  readable by its owner alone. The configuration holds no secret. The
  file's second line is a random one, so the digest of it that state keeps
  says nothing about the secret without the file. The file goes when the
  Worker stops declaring a secret or is deleted, and so does one a crashed
  write left. A secret that holds a carriage return is refused for local
  development: Wrangler's `.dev.vars` parser turns `\r` and `\r\n` into
  `\n` wherever they are, so the Worker could not get the value as it is.
- Every name a Worker is given is checked in one place, with Spelter's
  own: a secret, a variable and a binding may not share a name, and none
  may start with `SPELTER_`. Two bindings under one name are compared by
  what each is declared from, not by a value a deploy supplies, so two KV
  namespaces, or two secrets from different sources, under one name are
  refused too. Held secrets with equal values share a binding. The
  declaration compares them in memory and assigns each distinct value a
  number for that check. Only the number appears in the comparison.
  [Binding names](https://developers.cloudflare.com/kv/concepts/kv-bindings/)
  follow JavaScript identifier syntax, including `$`, `_` and Unicode
  letters. A digit may follow the first character. For a `secret_text`
  binding use ASCII letters, digits and underscores only. Wrangler skips
  names containing `$` or Unicode letters when reading `.dev.vars`.
  Plain variables and other bindings keep the wider rule. The deployer checks
  names before writing anything.
- A `Website` given a secret does not compile: its releases carry plain
  variables and Workers AI only, which `spelter_cloudflare::CarriedByARelease`
  names, and the compiler names the field that breaks it.

A Secrets Store secret is something else: one someone else keeps in the
account's store, which Spelter only looks up. Declare it as a
`secrets_store::Secret` with `cx.lookup` and read it through
`secrets_store::Read<S>`, whose `get()` asks Cloudflare for the value at
run time. Local development cannot read it.

Something that exists and that Spelter must not manage is looked up, not
named by a string: `cx.lookup(Help)` with
`pub Help: ai::SearchInstance = ai::SearchInstance::new("Help", "help-center")`.
The plan reads it; deploys never change or delete it.

## Local development

`cargo spelter dev` deploys the stack against local stand-ins and serves
every Worker in Wrangler: a KV namespace, D1 database, R2 bucket or queue
is a local name and identifier that Wrangler keeps its data under, a
declared secret is in a `.dev.vars` file beside the Worker's configuration,
and Workers AI, AI Search and Vectorize answer from
[recorded calls](workers-ai.md#local-fixture-format). Wrangler serves the
Worker named after `dev`, else a public one, on the port; the others are
reached through their service bindings. No credentials, no account, no
application `wrangler.toml` or `.dev.vars`. Source edits rebuild the native
program and the Wasm module in parallel. Wrangler reloads on the same URL
once both builds succeed and the source still matches. Fixture-only edits
reuse the last successful builds when available.

Schedules do not run by themselves in local Wrangler, and Wrangler's own
advice reaches only the first Worker of a session. When it is ready, `dev`
prints one command per schedule that runs it in the right Worker, through
Wrangler's local explorer:

```sh
curl -X POST 'http://127.0.0.1:8788/cdn-cgi/local/explorer/api/local/scheduled?worker=edge-notes-api-dev-…' \
  -H 'content-type: application/json' -d '{"cron":"0 3 * * *"}'
```

`cargo spelter dev --prepare` writes the configurations and prints them.
`cargo spelter check` type-checks the stack and its WebAssembly build.
`cargo spelter build --out DIR` builds the module for upload and checks it
against every Worker's bindings, with local stand-ins and no credentials.
`cargo spelter doctor` in a Worker project checks the wasm32 target, Node
and Wrangler.

## How the module is built

The module is the program's own binary, compiled for `wasm32-unknown-unknown`
with `--cfg spelter_function`, which leaves the deployer out, and processed
by the wasm-bindgen library pinned to the version the module links. No
`worker-build` or wasm-bindgen CLI is needed. Where a `wasm-bindgen` of
exactly that version is installed, `dev` uses it for the local module,
because it runs faster; a module that is uploaded or written out is always
made by the library, so it is the same wherever it is built. wasm-bindgen runs one start
function and workers-rs has one, so the module calls the program's `main` on
its first event; `main` returns the `App` and keeps it. The stack program then
runs with scope methods that declare nothing, as the Worker named by its
`SPELTER_FUNCTION` binding, to find the handlers. One module serves every
Worker of a stack.

The two builds of one program can disagree, for example through
`#[cfg(target_arch = "wasm32")]` on a field. `#[derive(Bindings)]` records,
in a WebAssembly build, each struct's fields and their types, and each Worker
checks the built module against what the deployer declared before anything
is uploaded or served. A module built with the deployer inside is refused.
Everything the program links must build for `wasm32-unknown-unknown`; when a
dependency does not, the build names it.

Cargo takes compiler flags from one place. Spelter passes its flag for the
`wasm32-unknown-unknown` target, so flags under `[target.wasm32-unknown-unknown]`
or a matching `[target.'cfg(...)']` in a Cargo config, and `RUSTFLAGS`, reach
the module's build with it. Flags under `[build] rustflags` do not: put what
the Worker needs under the target.

The stack program also runs when a Worker starts, to find its handlers, so
its body should only declare. A program that reads a file or calls a
service in its body fails there, and the error says so.

## Deploying

`cargo spelter deploy` creates the resources through Cloudflare's REST API,
named from the stack, stage and ID unless a name is given, and uploads each
Worker: the module, its bindings, the plain bindings that say which Worker
it is and which handler each consumed queue's batches go to, its cron
schedules and, with `.public()`, its `workers.dev` route. Queue consumers
are resources of their own, declared beside their Worker.
`.domain("api.example.com")` routes any hostname in an active zone of the
account, not only the apex; the domain is a resource of its own that
follows its Worker. A Worker is private by default. If someone enables its
`workers.dev` route outside Spelter, `drift` reports the change. A deploy finishes once
Cloudflare has attached the domain. Cloudflare issues its certificate after
that, usually within minutes, and HTTPS answers once it has: the deploy
does not wait, because the domains API reports no certificate status and
reading one would need a token that can read the zone's certificates.

A plan says what a replacement or deletion deletes with the object: every
key and value of a KV namespace, every table and row of a D1 database,
every vector of a Vectorize index, every message a queue has not
delivered. It says nothing for an R2 bucket: Cloudflare refuses to delete a
bucket that holds an object and Spelter never empties one, so such a
deletion fails and the objects stay.

Set `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID`, or configure
`Cloudflare::default().account(id)` with `Stack::provide`.

KV namespaces, queues, R2 buckets, D1 databases and Vectorize indexes carry
no tags, so ownership follows from state and from the name, and nothing is
kept anywhere else. An object state recorded is known by its ID, or for R2
and Vectorize, which have none, by its name and the time Cloudflare created
it: when someone deletes this stack's object and makes another under its
name, the plan refuses to change it and a destroy refuses to delete it,
whether the name was generated or fixed by hand. An adoption checks the
identity seen in the plan again before the write. When state has no record,
as after a create whose reply was lost, a generated name decides: it ends
in the suffix of the instance the engine chose when it planned the create,
and the engine records that instance in state before it asks for the
object, so an object found under exactly that name is this resource's. A domain is this stack's when it routes
to a script that carries its Worker's owner tag, and Worker scripts carry
that tag. A plan refuses to adopt a foreign `Worker`, `WorkerScript` or
`CustomDomain`. Choose another script name or hostname, or have the owner
remove the existing script or binding first. A Worker's `.adopt()` can
still take over a queue consumer.

For resources without tags, a create under a name fixed by hand, whose reply
was lost, cannot be told from someone else's object of that name, so the
next deploy refuses it and says to run it again with `--adopt`. A resource
records its account, and one deployed in another account is refused rather
than left behind.

A queue consumer is identified by its recorded consumer ID. If someone
replaces it, even with one that delivers to the same script, the plan
requires `--adopt` to take it over. Deleting the old consumer leaves the
replacement in place. Before deleting a Worker, the plan checks the
[account’s queues](https://developers.cloudflare.com/api/queues/methods/list/)
for consumers still delivering to it. If the plan leaves one in place,
it names the queue and consumer and refuses before the first deletion.
Move or remove that consumer first, or keep the Worker.

The upload metadata matches what `wrangler deploy --dry-run` sends for every
binding kind; [the comparison](../crates/spelter-cloudflare/src/remote/deploy_tests.rs)
runs in `scripts/check edge`.

### Endpoints deprecated upstream

Cloudflare's API reference marks every `/workers/scripts/{name}` endpoint
of the old script API deprecated. Spelter reads a Worker's tags and its
`workers.dev` settings, and deletes a Worker, through the Workers API that
replaces them (`GET` and `DELETE /workers/workers/{name}`). Two deprecated
calls remain, because Wrangler 4.156 still makes them for the same
operations and the reference documents no replacement Wrangler uses:

| Call | What for | Wrangler 4.156 |
| --- | --- | --- |
| `PUT /workers/scripts/{name}` | upload the module, its bindings and settings | `deploy` uploads with it; Spelter's upload is compared with Wrangler's dry run |
| `POST /workers/scripts/{name}/subdomain` | turn the `workers.dev` route on or off | `deploy` sets the route with it |

Not deprecated, and used as they are: a script's `deployments` and
`schedules`, a Worker's versions in the Workers API, the account's
`workers.dev` subdomain, and Worker domains.

## Check a token

Run `cargo spelter auth status cloudflare` in a project linking the provider.
Set `CLOUDFLARE_API_TOKEN` in the process environment. Also set
`CLOUDFLARE_ACCOUNT_ID` for an
[account-owned token](https://developers.cloudflare.com/fundamentals/api/get-started/account-owned-tokens/).
Spelter checks the account endpoint first when an account is configured.
It can also verify a user token, in which case it reports only the public
token ID. A successful check alone says nothing about a specific zone or
Worker. Use `Cloudflare::with_token_env("SITE_TOKEN")` for a named client
that reads only that variable.

For interactive use, `Cloudflare::with_wrangler()` can use a Wrangler login
when `CLOUDFLARE_API_TOKEN` is unset. Pass each permission with `--scope`
to `cargo spelter auth login cloudflare`. Spelter refuses an empty list
because [Wrangler requests every scope by default](https://developers.cloudflare.com/workers/wrangler/commands/general/).

## Logs

`.logs(true)` on a Worker enables persistent application logs and leaves
invocation logging off. Keep secrets and personal data out of log messages.

## Not yet verified on Cloudflare

Nothing in this guide has run against a Cloudflare account as it is
now. An earlier version of the provider deployed one live site,
[Sharing](testing.md), through the `Website` layer, before Workers were
declared as this guide shows. The calls that create KV namespaces, queues,
R2 buckets, D1 databases and Vectorize indexes, upload Worker scripts,
attach domains and set queue consumers have met only a
[simulated account](../crates/spelter-cloudflare/src/remote/simulator.rs),
built from Cloudflare's API reference. The Workers AI, AI Search and
Vectorize clients have met only recorded calls and `workerd`. Each item
below needs a check against a live account, with a token limited to it.

- **A deploy, replan and destroy of Edge Notes.** Run
  `cargo spelter deploy`, `plan` and `destroy` in `examples/edge` on a
  fresh stage: the plan after the deploy should be empty, the Worker
  should answer through its service binding and deliver through its queue,
  and nothing named after the stage should be left in the account.
- **Lists come in pages.** With more than one page of KV namespaces (over
  20) and of queues (over 100), plan a stack whose namespace and queue are
  on the last page: both should be found, not created again.
- **R2's bucket list continues by cursor.** The same with more R2 buckets
  than one page holds.
- **D1's list leaves out read replication.** Create a D1 database with
  read replication on, list databases, and compare with a get of that
  database: a plan of the stack should show no change.
- **Deletes of a queue, a consumer and a domain answer without a
  `result`.** Destroy a stage with each and see that the destroy reports
  success.
- **A queue takes one consumer.** Add a second consumer to a queue by hand
  and see Cloudflare's answer, which the deploy reports.
- **A bucket that holds an object cannot be deleted.** Put one object in a
  stage's R2 bucket and destroy the stage: the delete should fail, the
  object should stay, and the error should say why.
- **A Worker in use is not deleted.** Delete a Worker that a domain still
  routes to, then one a queue still delivers to: each should be refused.
  Delete one another Worker's service binding calls: it should be refused
  without `force` and deleted with it.
- **The deprecated version endpoint carries no annotations.** Upload a
  Worker and read its version from both `/workers/scripts/{name}` and the
  Workers API: only the second should name the deploy that made it.
- **Vectorize applies metadata index changes later.** Add a metadata index
  to an index and read it back at once and a minute later; a plan in
  between should say it is still to come, not change it twice.
- **A domain's certificate.** Attach a hostname in an active zone, and time
  how long until HTTPS answers after the deploy finishes.
- **A secret uploaded with the Worker.** Deploy Edge Notes with
  `EDGE_WRITE_TOKEN` and `STATE_PASSPHRASE` set: a write with the token should succeed and one
  without should answer 401, the Worker's settings should list
  `WRITE_TOKEN` as a secret without its value, and a deploy with a new
  token should make the old one fail. Then remove the field and deploy: the
  secret should be gone from the Worker.
- **What the forms in memory are held to.** The
  [parity test](../crates/spelter-cloudflare/parity/tests/differential.rs)
  compares them with local Wrangler 4.156. These observations still need
  checking on Cloudflare.
  - Wrangler accepts four 64,001-byte messages in a batch. Memory rejects
    those 256,004 bytes under the [decimal KB limit](https://developers.cloudflare.com/queues/platform/limits/).
    Wrangler accepts an individual message of exactly 128,000 bytes and
    a batch of exactly 256,000 bytes. Check how much of the per-message
    limit production uses for metadata near the 127,900-byte cutoff. Wrangler reports `Unknown Internal Error (15000)`
    on larger sends and rejects an empty batch.
  - The local consumer receives first attempts in send order. Cloudflare
    [only promises best-effort ordering](https://developers.cloudflare.com/queues/configuration/javascript-apis/).
  - KV applies its key byte limit to a list prefix, but accepts empty and
    dot prefixes. R2 accepts empty and dot keys and a prefix longer than
    its key limit.
  - Wrangler accepts two 1,000,000-byte BLOBs in one row. The encoded
    row includes a header, so memory refuses it. Verify all four
    [D1 limits](https://developers.cloudflare.com/d1/platform/limits/)
    in production, including the boundary and the refusal text.
  - Local Wrangler served bindings named `$KV` and `東京`. Verify those
    names in production. The deployer uses [Unicode XID](https://www.unicode.org/reports/tr31/)
    plus JavaScript's extra characters. It can refuse a small set of
    JavaScript ID characters whose normalization breaks identifier syntax.
  - D1 stores bound whole numbers as `REAL` without column affinity.
    [Its type table](https://developers.cloudflare.com/d1/worker-api/#type-conversion)
    allows `REAL` or `INTEGER`. Check multi-statement rollback, offsets
    after a semicolon, duplicate column names and exact refusal text too.
  - A service binding returns a plain 500 for a failed handler. Check the
    response body and headers as well as the status.
- **Persisted logs.** Deploy a Worker with `.logs(true)`, call it, and find
  its `log!` line in the dashboard's logs and none of its invocation logs.
- **Workers AI.** Deploy [Triage](../examples/triage) and send it one
  message: the model's answer should parse as the typed decision.
- **AI Search and Vectorize.** Deploy a Worker given `ai::Search<S>` on an
  existing instance and `vectorize::Vectors<I>`, then search once and
  insert and query one vector: each answer should parse in the shape the
  recorded calls have.

## Website: sites deployed before

`Website` is a compatibility layer for sites deployed before Workers were
declared in a stack. It takes a Worker with the ID `Site` whose fields are
variables and Workers AI, and deploys it as the `WorkerScript` `Site` and,
in `prod`, the `CustomDomain` `Apex`, with the same props as before, so an
existing site plans as unchanged for the same build. Its releases,
`cargo spelter build --stage prod --out release`, the
[protected publisher](../crates/spelter-cloudflare/proof) and its Lean
policy are unchanged.

What the publisher compares does not make a release reviewed.
`spelter-publish --check` compares the record of bindings the module
carries, `spelter.bindings.v1` in `index_bg.wasm`, with the record, the
contract and the bindings in `release.json`. Every one of them comes from
the release directory, which the application's own build writes. The
comparison catches an honest mismatch, such as a module built from other
code than the record beside it. It does not catch a hostile build, which
can change the module, the record, the contract and the bindings together.
What protects production does not trust the release: a release may give
the Worker plain-text variables only, never a store, a queue or another
Worker, and at publication the Lean policy checks the live plan, under the
stage's lock, and allows at most one write: an in-place update of the
existing `Site` Worker's code, assets, variables, limits and compatibility
date, with its domain unchanged and no `workers.dev` or preview address.

```rust
vars! { pub ShowDates: bool = true; }

#[derive(Bindings)]
pub struct SiteDeps { show_dates: Var<ShowDates> }

fn main() -> Website {
    Website::new("blog", "example.org", Worker::new("Site").handler(serve))
        .state_d1("blog-state")
        .assets("public")
}
```

`Website` keeps `.preview_stages(subdomain)`, `.logs`, `.assets`,
`.browser`, limits and [shared D1 state](../state-worker). In `cargo spelter
dev` it runs its Worker like any other. New programs declare Workers in a
stack. Compare live code and assets with [scripts/verify-worker](../scripts/verify-worker).
