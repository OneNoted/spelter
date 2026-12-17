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
use spelter_cloudflare::{kv, queues, worker::{self, Request, Response, Service, Worker}};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Change { key: String }

spelter::declare! {
    pub Notes: kv::Namespace = kv::Namespace::new("Notes");
    pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(fetch).handler(consume);
}

#[derive(Bindings)]
pub struct ApiDeps {
    notes: kv::Store<Notes>,
    changes: queues::Send<Changes>,
}

#[derive(Bindings)]
pub struct GatewayDeps {
    api: Service<Api>,
}

async fn fetch(deps: &ApiDeps, request: Request) -> worker::Result<Response> { /* ... */ }
async fn consume(deps: &ApiDeps, batch: queues::Batch<Changes>) -> worker::Result<()> { /* ... */ }
async fn gateway(deps: &GatewayDeps, request: Request) -> worker::Result<Response> {
    deps.api.fetch(request).await
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    cx.add(Api);
    let gateway = cx.add(Worker::new("Gateway").handler(gateway).public());
    Ok(outputs! { url: gateway.url })
}

// src/main.rs
fn main() -> App {
    Stack::new("edge-notes").program(edge_notes::stack)
}
```

The crate's `Cargo.toml` lists `spelter`, `spelter-cloudflare` and what its
own code uses. It has no `cfg`, no second `main`, no target tables, no
`crate-type` and no metadata table. [Edge Notes](../examples/edge) is this
program; [Triage](../examples/triage) is a Worker given Workers AI.

## Handlers and triggers

The second argument of a handler chooses what starts the Worker:

| Event | Trigger | Returns |
| --- | --- | --- |
| `worker::Request` | HTTP: a service binding, a domain, or `workers.dev` | `worker::Result<Response>` |
| `queues::Batch<Q>` | Messages from the queue `Q`. The Worker becomes its consumer | `worker::Result<()>` |
| `cron::Tick` | The schedules given with `.cron("0 * * * *")` | `worker::Result<()>` |

A Worker has at most one handler per kind of event and at least one. A
second HTTP handler, a Worker with no handler, `.public()` without an HTTP
handler, and `.cron()` without a scheduled handler do not compile. The
[compile-fail tests](../crates/spelter-cloudflare/tests/ui) hold the
messages.

`Request` and `Response` are the `http` crate's types with a body a test
can build from bytes, so a handler runs in an ordinary native test:
`route(&deps, Request::post("/", "I need a receipt")).await`. See
[Triage's test](../examples/triage/tests/route.rs).

## Capabilities

Each capability is one `impl Bindings<Worker>`: the binding the script gets,
shown in the plan, and the client. A binding is named after the declaration
it reaches, so `kv::Store<Notes>` is `NOTES`. A Cloudflare binding gives the
Worker the whole resource; the capability says so, and none pretends to be
narrower than the platform enforces.

| Field | Reaches | The Worker may | Client |
| --- | --- | --- | --- |
| `kv::Store<N>` | `kv::Namespace`, created | read and write every key | `KvStore` |
| `queues::Send<Q>` | `queues::Queue<T>`, created | send `T` | `send`, `send_batch` |
| `r2::Objects<B>` | `r2::Bucket`, created | read and write every object | `Bucket` |
| `d1::Sql<D>` | `d1::Database`, created | run any SQL | `D1Database` |
| `vectorize::Vectors<I>` | `vectorize::Index`, created | query, insert, upsert and delete | typed client |
| `worker::Service<W>` | another declared Worker with an HTTP handler | call it | `fetch` |
| `vars::Var<V>` | a value declared with `vars!` | read it; it is public | the value |
| `secrets::Value<S>` | a Secrets Store secret, looked up | read its value at run time | `get` |
| `ai::Run` | Workers AI on the account | run any model, billed to the account | typed client |
| `ai::Search<S>` | an AI Search instance, looked up | search, chat and manage it | typed client |

Something that exists and that Spelter must not manage is looked up, not
named by a string: `cx.lookup(Help)` with
`pub Help: ai::SearchInstance = ai::SearchInstance::new("Help", "help-center")`.
The plan reads it; deploys never change or delete it.

## Local development

`cargo spelter dev` deploys the stack against local stand-ins and serves
every Worker in Wrangler: a KV namespace, D1 database, R2 bucket or queue
is a local name and identifier that Wrangler keeps its data under, and
Workers AI, AI Search and Vectorize answer from
[recorded calls](workers-ai.md#local-fixture-format). Wrangler serves the
Worker named after `dev`, else a public one, on the port; the others are
reached through their service bindings. No credentials, no account, no
application `wrangler.toml` or `.dev.vars`. Edits rebuild the module and
reload Wrangler on the same URL; editing the fixtures reloads too.

`cargo spelter dev --prepare` writes the configurations and prints them.
`cargo spelter check` type-checks the stack and its WebAssembly build.

## How the module is built

The module is the program's own binary, compiled for `wasm32-unknown-unknown`
with `--cfg spelter_function`, which leaves the deployer out, and processed
by the wasm-bindgen library pinned to the version the module links. No
`worker-build` or wasm-bindgen CLI is installed. wasm-bindgen runs one start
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

## Deploying

`cargo spelter deploy` creates the resources through Cloudflare's REST API,
named from the stack, stage and ID unless a name is given, and uploads each
Worker: the module, its bindings, the two plain bindings that say which
Worker it is, its queue consumers, its cron schedules and, with `.public()`,
its `workers.dev` route. `.domain("api.example.com")` routes any hostname in
an active zone of the account, not only the apex; the domain is a resource
of its own. A Worker is private by default.

Set `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID`, or configure
`Cloudflare::default().account(id)` with `Stack::provide`.

KV namespaces, queues, R2 buckets and D1 databases carry no tags, so
ownership is a claim. Before it creates an object the provider claims its
name for the resource instance in a D1 database in the account,
`spelter-claims`, and it releases the claim when it deletes the object. An
object at a claimed name is found again after a lost reply; one that nobody
claimed, or another stack claimed, is refused unless the deploy adopts it.
Worker scripts carry an ownership tag as before. A resource records its
account, and one deployed in another account is refused rather than left
behind.

The upload metadata matches what `wrangler deploy --dry-run` sends for every
binding kind; [the comparison](../crates/spelter-cloudflare/src/remote/deploy_tests.rs)
runs in `scripts/check edge`.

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

## Website: sites deployed before

`Website` is a compatibility layer for sites deployed before Workers were
declared in a stack. It takes a Worker with the ID `Site` whose fields are
variables and Workers AI, and deploys it as the `WorkerScript` `Site` and,
in `prod`, the `CustomDomain` `Apex`, with the same props as before, so an
existing site plans as unchanged for the same build. Its releases,
`cargo spelter build --stage prod --out release`, the
[protected publisher](../crates/spelter-cloudflare/proof) and its Lean
policy are unchanged; the build writes the binding contract the publisher
checks into the module, after checking the module against the declaration.

```rust
vars! { pub ShowDates: bool = true; }

#[derive(Bindings)]
pub struct Blog { show_dates: vars::Var<ShowDates> }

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
