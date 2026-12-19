<img src="assets/icon.svg" width="64" height="64" alt="">

# Spelter

Write infrastructure beside the Rust code that uses it. A binding is a
typed dependency that Spelter can inspect at deployment time and connect at
runtime. If you know [Alchemy](https://alchemy.run), think of that, but in
Rust, with a plan you can check before it runs.

Here is the redirect service from [Links](examples/links), a URL shortener
running on Kubernetes.

```rust
spelter::declare! {
    /// Follows a short link and queues the click.
    pub RedirectService: Deployment<Redirect> = Deployment::new("redirect").handler(serve);
}

/// What the service is given: a database login that may only read, the
/// cache, and the right to queue clicks. Nothing else reaches its pod.
#[derive(Bindings)]
pub struct Redirect {
    database: Database<Reader>,
    cache: Cache,
    clicks: ClickSender,
}

async fn serve(redirect: Redirect) -> Result<Router> {
    Ok(Router::new()
        .route("/ready", get(ready))
        .route("/{slug}", get(follow))
        .with_state(Arc::new(redirect)))
}

async fn follow(
    State(redirect): State<Arc<Redirect>>,
    Path(slug): Path<String>,
) -> Result<Location, StatusCode> {
    let target = redirect.target(&slug).await?;
    redirect.queue(&slug).await?;
    Ok(Location::temporary(&target))
}
```

Each field is a typed binding: Spelter grants it when it deploys and
connects it in the pod. The handler is a plain `async fn`, and what it
returns says how it runs: a `Router` is served, so Spelter listens, answers
the readiness probe and drains requests when the pod stops, and `()` is a
process that runs until it ends or is told to stop. The
[analytics worker](examples/links/src/analytics.rs) gets the consumer
credential and a different database role.

The [gateway](examples/links/src/gateway.rs) only needs two addresses. Each
comes from the server's declaration, so a name and a port are stated once.

```rust
#[derive(Bindings)]
pub struct Gateway {
    redirects: Service<RedirectService>,
    management: Service<ManagementService>,
}
```

You can trace each dependency to its Rust field before starting a cluster.

[The application](examples/links/src/lib.rs) adds each workload to a
namespace. Its whole [`main`](examples/links/src/main.rs), which deploys
the stack and runs in every pod, is

```rust
use spelter::{App, Stack};

fn main() -> App {
    Stack::new("links").program(links::stack)
}
```

## Try it

Use a checkout of this repository and Rust 1.94.1 or later, the minimum the
workspace declares. The suites and CI run on 1.96.1; nothing tests 1.94.1.
Install the command once or use a
[checkout-local launcher](docs/stacks.md#run-a-stack-from-the-app).

```sh
cargo install --locked --path crates/cargo-spelter
cargo spelter doctor
cargo spelter plan --help
```

For a first deployment without cloud credentials, start with the
[Files provider](examples/files/src/main.rs). It manages two files under
`target/files-example/demo` in the example project.

```sh
cd examples/files
cargo spelter graph --stage demo
cargo spelter explain Greeting --field bytes --stage demo
cargo spelter plan --stage demo
cargo spelter deploy --stage demo
cargo spelter plan --stage demo
cargo spelter destroy --stage demo
```

The second plan should have no changes. For a dedicated review step, follow
the [saved plan walkthrough](docs/approvals.md). In scripts, `deploy` and
`destroy` require `--yes`. Review a new plan if either command stops for
work outside the plan it displayed.

### Route support requests with Workers AI

The [Workers AI walkthrough](docs/workers-ai.md#try-the-application) uses
local fixtures to route a receipt request to `billing` without an account.
Its optional `--sdk bundled` flag copies the SDK into the project.

### The same API on Lambda and on Workers

[Notes](examples/notes) runs on Lambda and [Edge Notes](examples/edge) on
Workers, and their APIs are written the same way: a secret and a variable
declared once, a struct of what the handler is given, and a handler that
returns `spelter::Result`.

```rust
spelter::secret! {
    /// Whoever sends this token may write notes.
    pub WriteToken = "NOTES_WRITE_TOKEN";
}

vars! {
    /// The longest note the API keeps, in bytes.
    pub MaxNoteBytes: usize = 4096;
}

#[derive(Bindings)]
pub struct ApiDeps {
    read: s3::GetObject<Notes>,     // on Workers: notes: kv::Store<Notes>
    write: s3::PutObject<Notes>,
    max_note_bytes: Var<MaxNoteBytes>,
    token: SecretValue<WriteToken>,
}

async fn serve(deps: &ApiDeps, request: lambda::Request) -> Result<lambda::Response<lambda::Body>> {
    // ...
}
```

For deployments, configure a [stage key](docs/stacks.md#protecting-a-stage)
and keep the passphrase separate from the write token. Dev has its own key.

```rust
Stack::new("notes").state_passphrase_env("STATE_PASSPHRASE").program(notes::stack)
```

Each host delivers the variable and the secret its own way: an environment
variable and an encrypted parameter on Lambda, a plain text binding and a
secret uploaded with the Worker on Cloudflare. A unit test builds `ApiDeps`
in memory and calls the handler. See [Notes and Jobs](docs/aws.md) and
[Edge Notes](docs/cloudflare.md).

### Run a service on Kubernetes

[Start a Kubernetes service](docs/kubernetes.md#start-in-an-empty-directory)
to run an Axum handler locally and see a saved edit roll out.

For the full Links application, run these commands from the repository root.

```sh
cd examples/links
cargo spelter graph --json
cargo spelter explain management/Service --field name
cargo spelter dev -- python3 ../../scripts/test_links.py
```

This creates a temporary kind cluster, builds the Rust application, runs the
migration, tests HTTP requests and click counting through the gateway, then
removes the cluster. Run `cargo spelter dev` to keep it running while you
edit. Links uses disposable storage.

## Write a provider

Run `cargo spelter new provider linear` for a project with an in-memory service.
[Build and test the provider](docs/providers.md#start-with-a-working-crate)
against an independent, disposable fixture.

## Choose a guide

| Goal | Start here |
| --- | --- |
| Add Spelter to an application | [Entry points, typed dependencies and stages](docs/stacks.md) |
| Write or extend a provider | [Scaffolding, configurations, lifecycle and test suite](docs/providers.md) |
| Understand and verify a change | [Graphs, policies, approvals, receipts and Lean](docs/approvals.md) |
| Deploy Rust services on Kubernetes | [Kubernetes](docs/kubernetes.md) and [Links](examples/links/README.md) |
| Run a Lambda with S3 or SQS | [Notes and Jobs](docs/aws.md) |
| Run or publish a Rust Worker | [Edge Notes and Sharing](docs/cloudflare.md) |
| Move a stage to shared state | [State migration](docs/stacks.md#moving-state) and [D1](state-worker) |
| Check the implementation | [Test suites and evidence](docs/testing.md), [design](docs/foundation.md) and [Alchemy coverage](docs/parity.md) |

## What a review covers

[Apply a saved plan](docs/approvals.md) with its approved digest to recheck it under the stage lock.
Lean checks effect records. You still trust the program, providers, Rust projection
and service responses. Keep [secrets](docs/stacks.md#secrets) out of ordinary
properties, public metadata and logs.

Spelter is under development. The [coverage checklist](docs/parity.md)
distinguishes local tests, live deployments and open work. Run
[`scripts/check`](scripts/check) for the full local gate. A regular
`cargo test` skips service-backed checks.
