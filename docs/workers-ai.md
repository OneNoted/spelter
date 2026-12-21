# Workers AI in a Rust Worker

The [Triage application](../examples/triage) routes messages to billing,
bug reports or general help. Locally and in its tests it answers from
recorded calls, so every example request runs without a Cloudflare account
or a charge.

## Try the application

Install the Worker tools (`cargo spelter doctor worker` lists them). In a
directory where you keep Rust projects, start the local server.

```sh
cargo spelter new worker support-desk --ai --sdk bundled
cd support-desk
cargo spelter permissions --json
cargo spelter dev --port 8787
```

The private [Inbox](../examples/triage/src/lib.rs) accepts nonblank POST
messages of at most 2,000 bytes; other methods show usage. Its only binding
is AI. In another terminal, with the server running:

```sh
curl --data 'I need a receipt' http://127.0.0.1:8787
```

You should see `billing`, and `The app crashed` gives `bug`. To try another
message, copy the first object in the `calls` array of `ai.fixtures.json`,
change only `input.state` in the copy to `Send my invoice`, and save. The
Worker reloads, and this request returns `billing`:

```sh
curl --data 'Send my invoice' http://127.0.0.1:8787
```

Keep the original calls: `cargo test` checks the handler against them.
`cargo spelter check` type-checks the stack and its WebAssembly build.

## What access costs

`ai::Run` can use every model and gateway on the account and incur
charges. A Worker has at most one such binding, named AI. A model name in
code does not narrow the permission.

## Search a collection of documents

`cx.lookup` borrows an existing AI Search instance in the default
namespace; Spelter never creates, changes or deletes it. Use compatibility
date 2026-03-27 or later. The Worker can manage the instance as well as
search and chat. Retrieved chunks do not show which passages shaped an
answer.

## Search your own vectors

Spelter can provision a Vectorize index:

- Changing its name, dimensions or metric replaces it. Metadata indexes
  change in place.
- The Worker gets the whole index, writes included.
- Match the embedding model and dimensions to the indexed documents.
- Remote mutations become searchable asynchronously.
- The typed query interface has no namespace selection or filters.
- For a custom model response you choose the type, and decoding happens at
  run time.

See the [working declarations](../crates/spelter-cloudflare/tests/fixtures/inference.rs).

## Local fixture format

Local development gives the Worker local clients for Workers AI, AI Search
and Vectorize, never a remote binding: Cloudflare's own AI development mode
[can run paid inference remotely](https://developers.cloudflare.com/workers-ai/configuration/bindings/).
The fixtures are `ai.fixtures.json` beside the package, or the file named
by `SPELTER_AI_FIXTURES`. A call matches `model`, `input` and the optional
`gateway` exactly, and has one of `output`, `bytes` or `error`.

- Indexes use binding names and exact cosine similarity. Writes are
  visible at once and reset when the isolate reloads.
- The optional `models` list supplies the catalog.
- Search fixtures are keyed by binding, method and exact input.
- An invalid file stops the build without printing its contents.

Fixture data lives only in a local entry module beside the Worker's local
configuration. The deployed module contains neither it nor the code that
reads it.

## Review a deployment

Run `cargo spelter permissions --stage prod --json` for routes and
`cargo spelter document --closed --stage prod` to build without credentials.
The [edge suite](../scripts/test_worker_ai.py) checks the module in workerd
with local services. Live provisioning and inference remain unverified.
