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
```

Each field is a typed binding. Spelter grants it at deploy time and
connects it in the pod. The whole `main`, which deploys the stack and runs
in every pod, is

```rust
use spelter::{App, Stack};

fn main() -> App {
    Stack::new("links").program(links::stack)
}
```

## Try it

From this checkout with Rust 1.100.1, put the local launcher first in
your shell. To install it permanently, use `cargo install --locked --path crates/cargo-spelter`.

```sh
cargo build --locked -p cargo-spelter
export PATH="$PWD/target/debug:$PATH"
cargo spelter doctor
cargo spelter plan --help
```

[Files](examples/files/src/main.rs) needs no credentials. It writes a greeting
and an index under `examples/files/target/files-example/demo`. Review the
two creates and confirm each prompt.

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

## Choose a guide

| Goal | Start here |
| --- | --- |
| Add Spelter to an application | [Entry points, typed dependencies and stages](docs/stacks.md) |
| Write or extend a provider | [Scaffolding, configurations, lifecycle and test suite](docs/providers.md) |
| Review a deployment | [Plans, policies and receipts](docs/approvals.md) |
| Run a service on Kubernetes | [Kubernetes](docs/kubernetes.md) and [Links](examples/links/README.md) with disposable storage |
| Run Lambda with S3 or SQS | [Notes and Jobs](docs/aws.md) |
| Publish a Worker | [Edge Notes and Sharing](docs/cloudflare.md) |
| Route support requests locally | [Workers AI with fixtures](docs/workers-ai.md) |
| Share a stage | [State migration](docs/stacks.md#moving-state) and [D1](state-worker) |
| Check the implementation | [Suites and limits](docs/testing.md) |

## What a review covers

Lean checks effect records. You trust the native program, providers,
Rust projection, state and service responses. Keep [secrets](docs/stacks.md#secrets)
out of public inputs and logs. Use a separate [stage key](docs/stacks.md#protecting-a-stage).

`cargo test` skips service tests. [`scripts/check`](scripts/check) runs
the local suites. They cannot establish live cloud behavior.
