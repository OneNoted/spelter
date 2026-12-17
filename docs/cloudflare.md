# Rust Workers on Cloudflare

## Check a token

Run `cargo spelter auth status cloudflare` in a project linking the provider.
Set `CLOUDFLARE_API_TOKEN` in the process environment. Also set
`CLOUDFLARE_ACCOUNT_ID` for an
[account-owned token](https://developers.cloudflare.com/fundamentals/api/get-started/account-owned-tokens/).
Spelter checks the account endpoint first when an account is configured.
It can also verify a user token, in which case it reports only the public
token ID. A successful check alone says nothing about a specific zone or
Worker. This check uses the default token client and takes no profile.
It never calls Wrangler. Use `Cloudflare::with_token_env("SITE_TOKEN")`
for a named client that reads only that variable.

For interactive use, `Website` and `Cloudflare::with_wrangler()` can use a
Wrangler login when `CLOUDFLARE_API_TOKEN` is unset. Run `wrangler login
--scopes-list` to review available permissions. Pass each permission with
`--scope` to `cargo spelter auth login cloudflare`. For example, to request
account read access only, run `cargo spelter auth login cloudflare --scope account:read`.
Deployment needs additional permissions. Spelter refuses an empty list
because [Wrangler requests every scope by default](https://developers.cloudflare.com/workers/wrangler/commands/general/).
Wrangler stores the login. Use `wrangler whoami` to inspect it.

## Local services

In [Edge Notes](../examples/edge), the gateway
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

The [API handler](../examples/edge/api/src/lib.rs) calls
`self.changes.send(Change { key }).await?`. Its `Consume<Change>` implementation
writes a receipt and acknowledges the message. The [entry point](../examples/edge/src/main.rs)
selects the root with `Wrangler::app::<Gateway>("edge-notes")`.
Spelter follows the service references, builds both Workers and supplies
their bindings to local Wrangler.

Install Node.js 24 and the Rust toolchain. From the repository root, run

```sh
rustup target add wasm32-unknown-unknown
npm install -g wrangler@4
cargo install --locked worker-build --version 0.9.0
cargo spelter doctor worker
cargo run --locked -p edge-notes -- dev --port 8788
```

For faster edits, install the `wasm-bindgen-cli` version that `doctor worker`
reports for your project. Spelter checks the version that Cargo actually built.
If the CLI is absent or mismatched, Spelter uses `worker-build`. Release
builds always use `worker-build` unless you select a custom build command.
For this checkout, install the matching CLI with
`cargo install --locked wasm-bindgen-cli --version 0.2.130`.

Generated Workers set `worker = true` under `[package.metadata.spelter]`.
They keep native debug information for the application and skip it for
dependencies. Remove `[profile.dev.package."*"]` from the generated
manifest to debug dependencies too.
With `wasm-bindgen` installed, the launcher can build the native host
and Wasm library concurrently on first use and during `dev --prepare`
rebuilds. Set
`CARGO_BUILD_JOBS` to bound their combined jobs. A value of one keeps the
builds sequential. The provider asks Cargo for the current artifact and
checks the binding contract before starting the server. A warm
`cargo spelter dev` skips the extra build until you edit a source file.
See the [local measurements](benchmarks.md).

At `http://127.0.0.1:8788`, `PUT /shopping` stores a note. Once the queue
consumer runs, `GET /processed/shopping` returns `yes`. On Rust edits,
`dev` rebuilds the native stack and the Wasm handlers. It keeps the old
handler running through compilation. Wrangler reloads the checked
configuration on the same listener. A failed build leaves the previous
handler available. Changing the set or order of Workers requires a restart.
The built-in dev build stores its modules under `target/spelter`.
The listener starts with the local stage's Worker names and storage.
Rebuilds use a private copy of that stage, so edits leave a prepared
configuration usable. Closing the listener removes the copy and its
intermediate bundles. Run `dev --prepare` again to keep a configuration
for the latest edits. A Worker added during a session can get a new
local storage identity on the next launch.

Spelter asks Wrangler to use [local `Request.cf` metadata](https://developers.cloudflare.com/workers/wrangler/system-environment-variables/)
so starting the server doesn't need a geolocation lookup. This setting
doesn't restrict network requests made by a handler or its build tools.

Use `cargo spelter new worker NAME` to start a private Worker.
Add `--ai` for [Workers AI with local fixtures](workers-ai.md).
The launcher links the SDK checkout it was built from if it is still
available. Use `--sdk bundled` to create a portable project with its
own copy of the Rust sources, or `--sdk /path/to/spelter` to select
a checkout explicitly.

For tests, `dev -- COMMAND` chooses a free port, sets `SPELTER_URL`
and `SPELTER_STAGE`, and stops Wrangler when the command exits.
`dev --prepare` writes local configurations and prints their paths as
a JSON array, with the public Worker first. `dev --prepare Api` selects
the API as the entry point. Run `scripts/edge-local --test` for the whole
round trip.

## A website in production

In [Sharing](https://github.com/notes-supply/sharing-is-caring/blob/main/src/edge.rs),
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

## Stage URLs and logs

`Website::private(stack, worker)` uses `CLOUDFLARE_ACCOUNT_ID` and needs no zone.
By default, Spelter keeps `workers.dev` and per-version URLs disabled.
In `prod`, a site with a custom domain uses the stack name. A private site
keeps the stage suffix, for example `support-desk-prod`. Switching between
them replaces the Worker. This keeps private code off the public Worker
while Spelter detaches the old domain. Check any routes you manage outside
the stack separately.

Use `.preview_stages("team")` only when you intend to expose **every deployed
stage except `prod`** to the public. The account must already own the
`team.workers.dev` subdomain. Spelter checks that label before upload and
returns the stage URL in `outputs`. A public preview receives the bindings
you declare, including any access to billable services. Use separate test
resources. Run `destroy --stage NAME` when you finish with a preview.

`.logs(true)` enables persistent application logs. It leaves invocation
logging off. Keep secrets and personal data out of log messages.
`cargo spelter logs --stage NAME -r Site --since 15m --limit 20` reads
[Workers Logs](https://developers.cloudflare.com/workers/observability/logs/workers-logs/)
for the script and version in state. `--tail` polls every five seconds.
The reader checks the version on returned events and deduplicates a
30-second overlap. Late records can fall outside this interval. Your token
needs permission to query telemetry.

## Bindings and releases

Text, numbers and booleans are public. Use `spelter_worker::Secret` for a
Secrets Store reference. KV, D1, R2, queue and service references can
select existing resources for a direct deployment. Remote provisioning
for the local example's service graph is still open. Local Wrangler maps
references to local bindings. It doesn't read production data.

Use [`Adapter`](../crates/spelter-worker/src/lib.rs) to wrap a platform
binding in a typed application client. The native declaration and Wasm
contract still name the underlying platform kind. See the [wrapper and
contract tests](../crates/spelter-worker/tests/contract.rs).

`cargo spelter build --stage prod --out release` runs `worker-build` and
the optional browser build, then compares the native binding declaration
with the contract embedded in the final Wasm. Missing, extra or mistyped
bindings stop the build. The new directory contains the module pair,
assets, public settings and digests. Rebuild older releases for format 2.

The [protected publisher](../crates/spelter-cloudflare/proof) checks the
release and the locked production plan with Lean 4. It can update the
existing Worker with public settings while leaving the domain unchanged.
It refuses new resource access. Direct deployments use the regular
Spelter approval path. See [shared D1 state and GitHub deployment](../state-worker)
for setup and recovery.

Compare live code and assets with [scripts/verify-worker](../scripts/verify-worker).
Its default is byte-for-byte equality. For zones with automatic
[Web Analytics](https://developers.cloudflare.com/web-analytics/get-started/),
`--web-analytics` allows a single Cloudflare beacon before `</body>`.
The verifier still compares every original HTML byte. Use `--assets-only`
for a public check without Cloudflare credentials.
