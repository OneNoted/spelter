# Workers AI in a Rust Worker

The [Triage application](../examples/triage) routes messages to billing,
bug reports, or general help. Its local version uses recorded answers.
You can run every example request without a Cloudflare account.

## Try the application

Install the [Worker tools](cloudflare.md#local-services). In a directory
where you keep Rust projects, run the following commands.

```sh
cargo spelter new worker support-desk --ai --sdk bundled
cd support-desk
cargo spelter permissions --json
cargo spelter dev --port 8787
```

`--sdk bundled` keeps the SDK sources in the new project. The permission
report lists one binding under
`resources.Site.access.additional.resources`. Its name is `AI` and its
type is `ai`. Leave the server running. In another terminal, try a request.

```sh
curl --data 'I need a receipt' http://127.0.0.1:8787
```

You should see `billing`. Try `The app crashed` to get `bug`.
Edit the message in the first call in `ai.fixtures.json`. Save the file,
then send that exact message to the same URL. An unrecorded message
causes the call to fail.

To check an edit without starting the server, run `cargo spelter check`.
It checks both the deployment binary and the Wasm handler. Use `dev` to
also check that the compiled handler and its bindings agree.

## How the binding works

The [handler](../examples/triage/src/lib.rs) declares its dependencies.

```rust
use spelter_worker::{Ai, Worker};

#[derive(Worker)]
pub struct Inbox {
    pub ai: Ai,
}
```

The native [entry point](../examples/triage/src/main.rs) passes
`Inbox { ai: Ai }` to `Website::private`. The Wasm handler receives a
client in the same field. The handler passes the customer message and
the routing instructions in separate fields to
[Clef Flash](https://developers.cloudflare.com/workers-ai/models/clef-flash/).

```rust
let model = self.ai.model("@cf/cloudflare/clef-flash");
let route = model.choose(
    &message,
    "Where should we send this support request?",
    &[
        ("billing", "Payments and receipts"),
        ("bug", "Something broke"),
        ("question", "General help"),
    ],
).await?;
```

`choose` checks that the selected answer belongs to the declared choices
and that each choice has a probability in range. The application still
decides what to do with a prediction.

The [client](../crates/spelter-worker/src/ai.rs) also supports these calls.

| Method | Expected model contract |
| --- | --- |
| `prompt(text)` | A prompt and a string in `response` |
| `chat(messages)` | `AiMessage::System`, `User`, or `Assistant` messages and a string in `response` |
| `stream(messages)` | A readable stream. Forward the raw events with `worker::Response::from_stream` and the model's content type |
| `embed(text)`, `embed_many(texts)` | One finite vector per text in `data` |
| `run::<T>(input)` | A serializable input and a response that deserializes as `T` |
| `run_bytes(input)` | Binary or streamed output |

Use `self.ai.models(filter)` to list models. To route a call through an
existing [AI Gateway](https://developers.cloudflare.com/ai-gateway/integrations/worker-binding-methods/),
use `self.ai.model(name).gateway(id)`.

**A deployed Worker gets the account's Workers AI binding.** The model name,
gateway, and choices in your Rust code describe calls. They do not restrict
the binding. Review the handler and the [resolved permission report](approvals.md)
before deployment. Deployments use the native
[Workers AI binding](https://developers.cloudflare.com/workers-ai/configuration/bindings/).
Calls can send data to Cloudflare and incur charges.

## Search a collection of documents

If you already use [Cloudflare AI Search](https://developers.cloudflare.com/ai-search/api/search/workers-binding/),
add `pub help: spelter_worker::AiSearch` to `Inbox`. In the native
entry point, pass `spelter_worker::AiSearch::new("help-center")`.
The instance must exist in the account's default namespace. It requires a
Worker compatibility date of 2026-03-27 or later. This single instance
binding works independently of `Ai` and `Vectorize`.

Use `self.help.info().await?` to read the instance configuration and
indexing status. `self.help.stats().await?` reports [indexing progress](https://developers.cloudflare.com/ai-search/api/instances/workers-binding/#stats).
For example, `completed` and `failed` count items, and `queued` counts
items waiting to be processed. An absent counter is `None`. A query with
no matches alone cannot tell you whether indexing has finished.

```rust
let results = self.help.search(&message, 3).await?;
for chunk in results.chunks {
    // The score and text belong to this passage in the source document.
    let source = chunk.item.key;
}
```

To ask the instance to generate an answer, use `self.help.chat(messages)`
or `self.help.stream(messages)` with the same `AiMessage` type as Workers
AI. A chat answer contains `content` and the retrieved `chunks`. Retrieval
alone cannot tell you whether the model used a particular passage.

The permission report records the instance name. Cloudflare's binding also
allows [management operations](https://developers.cloudflare.com/ai-search/api/instances/workers-binding/).
The Rust client exposes instance information, indexing progress, search
and chat. Review the whole grant.

## Search your own vectors

Add a `pub docs: spelter_worker::Vectorize` field to `Inbox`. In the native
entry point, initialize it with `spelter_worker::Vectorize::new("support")`.
This binds an existing [Vectorize v2 index](https://developers.cloudflare.com/vectorize/reference/client-api/)
in the Worker account. It grants access to the whole index, including writes.
Spelter does not provision the index.

Choose the same embedding model and dimensions that you used to index
the documents. In the handler, ask for the closest matches.

```rust
let embedding = self.ai.model(model_name).embed(&message).await?;
let matches = self.docs.query(&embedding, 3).await?;
```

`describe` returns dimensions and the current record count. Use
`get::<Tags>` to fetch records by ID. `query` and `query_by_id` return
IDs and scores. `query_with_metadata::<Tags>` also decodes the stored
metadata. `insert`, `upsert`, and `delete` return a mutation ID. Use
`upsert` to replace a record and its metadata. Remote changes become
searchable asynchronously.

## Local fixture format

Spelter injects local clients into the dev build. It never gives those
clients a remote binding. Cloudflare's own Workers AI development mode
[can run paid inference remotely](https://developers.cloudflare.com/workers-ai/configuration/bindings/).
The local client matches `model`, `input`, and the optional `gateway` exactly.
Each call must have one of `output`, `bytes`, or `error`.

For example, set `model_name` to `"local-embed"` for this **local** test.
The synthetic index has two dimensions.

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

`DOCS` is the binding name. The local index uses exact cosine similarity.
Writes are visible immediately and reset when the isolate reloads.
The optional `models` array supplies the local catalog. To simulate an AI
Search instance, set `searches.HELP` to an array of recorded calls keyed
by `method`. Include `input` for `search` and `chatCompletions`. Omit it
for `info` and `stats`. Each call needs one of `output`, `bytes` or
`error`. See the
[fixture data](../scripts/test_worker_ai.py) and
[executable examples](../crates/spelter-worker/tests/fixtures/inference.rs) for streaming, errors,
catalog queries, gateway routing, and index updates.

Use synthetic data. The local module cache contains the fixtures.
`SPELTER_AI_FIXTURES` selects a different file. A missing match or a missing
index fails locally. A malformed file leaves the previous build serving.
The release build omits the local clients and fixtures. Keep them outside
public assets. The standard builder rejects an asset directory that includes
the selected fixture or overlaps the module cache. It cannot detect copies
made by application code or custom build scripts.

## Check the production modules locally

`scripts/check edge` builds the [starter](../examples/triage) and a
[second handler](../crates/spelter-worker/tests/fixtures/inference.rs).
Both run from the release JavaScript and Wasm in `workerd`. The
[test configuration](../scripts/test_worker_ai.py) connects the runtime's
AI and Vectorize clients to local HTTP services. A local Worker handles
AI Search calls over RPC. The [service checks](../crates/spelter-worker/tests/fixtures/models.mjs)
verify request fields, gateway selection, streaming and error handling
without using the development fixtures.

The replies are synthetic. These checks cannot confirm the responses of
a live model, the time it takes a remote index to update, or which
bindings an account can use.

## Review a deployment

For a remote plan, set `CLOUDFLARE_ACCOUNT_ID` and
[configure access](cloudflare.md#check-a-token). The generated Worker has
no public domain or preview URL. Inspect the saved plan before applying it.

```sh
review=$(mktemp -d)
cargo spelter plan --stage review --out "$review/site.plan" --json
cargo spelter permissions "$review/site.plan" --json
```

Use the [shared approval flow](approvals.md) to review the plan and the
requested permissions. A policy without the AI binding refuses the addition.
The separate [production publisher](../crates/spelter-cloudflare/proof)
only permits public text bindings. It cannot deliver an AI Worker.
