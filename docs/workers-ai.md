# Workers AI in a Rust Worker

The [Triage application](../examples/triage) routes messages to billing,
bug reports, or general help. Its local version and its tests use
recorded answers. You can run every example request without a Cloudflare
account or a charge.

## Try the application

Install the Worker tools (`cargo spelter doctor worker` lists them). In a
directory where you keep Rust projects, run:

```sh
cargo spelter new worker support-desk --ai --sdk bundled
cd support-desk
cargo spelter permissions --json
cargo spelter dev --port 8787
```

`--sdk bundled` keeps the SDK sources in the new project. The project has
`src/lib.rs`, `src/main.rs` with `fn main() -> App`, `ai.fixtures.json` and
`tests/route.rs`; its `Cargo.toml` lists `spelter` and `spelter-cloudflare`.
The permission report lists the Worker `Inbox` with one binding under
`access.bindings.ai`: `{"name": "AI", "type": "ai"}`. Leave the server
running and, in another terminal:

```sh
curl --data 'I need a receipt' http://127.0.0.1:8787
```

You should see `billing`. Try `The app crashed` to get `bug`. To try another
message, copy the first object in the `calls` array in `ai.fixtures.json`.
Change only `input.state` in the copy to `Send my invoice`. Save the file.
The Worker reloads and this request should return `billing`.

```sh
curl --data 'Send my invoice' http://127.0.0.1:8787
```

Keep the original calls. Run `cargo test` to check the handler against them.
`cargo spelter check` type-checks the stack and its WebAssembly build.

## How the binding works

The [handler](../examples/triage/src/lib.rs) is a plain `async fn`. What it
is given is a struct with one capability:

```rust
spelter::declare! {
    pub Inbox: Worker<InboxDeps> = Worker::new("Inbox").handler(route);
}

#[derive(Bindings)]
pub struct InboxDeps {
    pub ai: ai::Run,
}

pub async fn route(deps: &InboxDeps, request: Request) -> Result<Response> {
    let message = request.text().await?;
    let route = deps
        .ai
        .model("@cf/cloudflare/clef-flash")
        .choose(&message, "Where should we send this support request?", &[
            ("billing", "Payments and receipts"),
            ("bug", "Something broke"),
            ("question", "General help"),
        ])
        .await?;
    Ok(Response::ok(route.choice))
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let inbox = cx.add(Inbox);
    Ok(outputs! { worker: inbox.name })
}
```

The field is the binding and the client. The customer message and the
routing instructions travel in separate fields to
[Clef Flash](https://developers.cloudflare.com/workers-ai/models/clef-flash/).
`choose` checks that the answer is one of the named options with valid
probabilities.

`ai::Run` grants inference on the account: every model and gateway, billed
to the account, whichever the code names. Cloudflare allows one AI binding
per Worker, named `AI`. `model(name)` also offers `prompt`, `chat`,
`stream`, `embed`, `embed_many`, `run::<T>(input)` for a model-specific
input and `run_bytes` for binary or streamed output; `.gateway(id)` routes
through an existing AI Gateway. `models(filter)` reads the catalog. A
stream is a `worker::Body`: return it as a response body or read it with
`bytes().await`.

A native test hands the handler a client that answers from recorded calls:

```rust
let deps = InboxDeps { ai: ai::Run::fixtures(include_str!("../ai.fixtures.json"))? };
let response = route(&deps, Request::post("/", "I need a receipt")).await?;
```

The fixture reader is left out of the Worker module.

## Search a collection of documents

If you already use [Cloudflare AI Search](https://developers.cloudflare.com/ai-search/api/search/workers-binding/),
declare the instance and look it up; Spelter never creates, changes or
deletes it. It must be in the account's default namespace and needs a
compatibility date of 2026-03-27 or later.

```rust
spelter::declare! {
    pub Help: ai::SearchInstance = ai::SearchInstance::new("Help", "help-center");
}

#[derive(Bindings)]
pub struct InboxDeps {
    pub ai: ai::Run,
    pub help: ai::Search<Help>,
}

// in the stack:
cx.lookup(Help);
```

`deps.help.info()` reads the instance configuration and indexing status,
and `stats()` reports [indexing progress](https://developers.cloudflare.com/ai-search/api/instances/workers-binding/#stats);
an absent counter is `None`. `search(query, limit)` returns passages with
scores and source keys. `chat(messages)` and `stream(messages)` ask the
instance's chat model to answer from the index; a chat answer carries the
retrieved chunks, which do not say which ones the model used. Cloudflare's
binding also allows the instance's management operations; the permission
report names the instance.

## Search your own vectors

A Vectorize index is a resource the provider creates:

```rust
spelter::declare! {
    pub Docs: vectorize::Index = vectorize::Index::new("Docs", 768u32, vectorize::Metric::Cosine);
}

#[derive(Bindings)]
pub struct InboxDeps {
    pub ai: ai::Run,
    pub docs: vectorize::Vectors<Docs>,
}
```

Dimensions, metric and name are fixed when the index is created; changing
one replaces the index. `metadata_indexes` can change in place. The binding
grants the whole index, writes included. Use the same embedding model and
dimensions that indexed the documents:

```rust
let embedding = deps.ai.model(model_name).embed(&message).await?;
let matches = deps.docs.query(&embedding, 3).await?;
```

`describe` returns dimensions and the record count, `get::<Tags>` fetches
records by ID, `query` and `query_by_id` return IDs and scores, and
`query_with_metadata::<Tags>` decodes stored metadata. `insert`, `upsert`
and `delete` return a mutation ID; remote changes become searchable
asynchronously.

## Local fixture format

Local development gives the Worker local clients for Workers AI, AI Search
and Vectorize, never a remote binding: Cloudflare's own AI development mode
[can run paid inference remotely](https://developers.cloudflare.com/workers-ai/configuration/bindings/).
The fixtures are `ai.fixtures.json` beside the package, or the file named
by `SPELTER_AI_FIXTURES`. A call matches `model`, `input` and the optional
`gateway` exactly, and has one of `output`, `bytes` or `error`.

```json
{
  "calls": [
    {
      "model": "local-embed",
      "input": { "text": ["I need a receipt"] },
      "output": { "data": [[1.0, 0.25]] }
    }
  ],
  "indexes": {
    "DOCS": {
      "dimensions": 2,
      "vectors": [
        { "id": "billing", "values": [1, 0], "metadata": { "slug": "receipt" } },
        { "id": "login", "values": [0, 1] }
      ]
    }
  }
}
```

`DOCS` is the binding name, named after the declaration. The local index
uses exact cosine similarity; writes are visible at once and reset when the
isolate reloads. The optional `models` array supplies the catalog. To
simulate an AI Search instance, set `searches.HELP` to recorded calls keyed
by `method`, with `input` for `search` and `chatCompletions` and none for
`info` and `stats`. An invalid fixture file stops the local build with the
position of the error and without echoing its contents.

Fixture data lives only in a local entry module beside the Worker's local
configuration. The module that is deployed never contains it, nor the code
that reads it.

## Check the deployable module locally

`cargo spelter document --closed --stage prod` builds the module a deploy
would upload and names its directory, without credentials or a plan.
[scripts/test_worker_ai.py](../scripts/test_worker_ai.py) loads that module
in `workerd` with the Workers AI, AI Search and Vectorize bindings a
deployed Worker gets, answers their HTTP and RPC calls from
[local services](../crates/spelter-cloudflare/tests/fixtures/models.mjs),
and checks that no fixture or developer path reached the module.

## Review a deployment

`cargo spelter permissions --stage prod --json` shows each Worker's
bindings by field. A Vectorize or AI Search binding names the declared
resource it reaches; the review resolves the names.
