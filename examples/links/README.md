# Links

A URL shortener with an authenticated editor, public redirects and an
asynchronous click counter. The application and its infrastructure share
one Rust crate. Start at [`stack`](src/lib.rs) for what runs where, or
[`Redirect`](src/redirect.rs) for a request from beginning to end. Each
workload is declared beside its handler, a plain `async fn` of what it is
given. The one [`main`](src/main.rs) deploys the stack and, built into the
image, runs in every pod: the provider tells a pod which workload it is,
and the program finds that workload's handler the way it declared it.

All six workloads that run Rust ship in one image. Changing the compiled
gateway therefore updates the others and runs a new migration Job, which
the services wait for. [The migration](src/database.rs) can run
repeatedly. Give a workload [another binary](../../docs/kubernetes.md#the-image)
when it needs independent releases.

## Run it

Install the [Cargo command](../../README.md#try-it) and the
[local Kubernetes tools](../../docs/kubernetes.md#local-development).
From this directory, inspect the application and run an HTTP test.

```sh
cargo spelter explain redirect
cargo spelter explain management/Service --field name
cargo spelter dev -- python3 ../../scripts/test_links.py
```

Spelter creates a temporary kind cluster, builds one Rust image, loads
it into the cluster, deploys the services and forwards the gateway to
loopback. The [test client](../../scripts/test_links.py) obtains the
generated editor token from the temporary cluster. It creates a link,
follows the redirect twice and waits for both clicks. The command exits
after deleting the cluster.

For a longer session, run `cargo spelter dev --port 0`. The terminal prints
the gateway URL and streams logs. Edit a handler, save and wait for the
new pods to become ready. Use the same URL after the rollout. Stop with
Ctrl-C. To explore the resource graph without starting a cluster, run
`cargo spelter graph --json` or `cargo spelter graph --dot | dot -Tsvg > links.svg`.

## Follow one click

```text
                   Gateway
                /           \
         Management         Redirect ──→ Redis cache
             │                  │
             │                  ├──────→ Redis stream
             ↓                  ↓             │
                PostgreSQL ←─────────── Analytics
                     ↑
               Migration, cleanup
```

1. [Gateway](src/gateway.rs) routes `POST /links` and `GET /links/{slug}` to
   [Management](src/management.rs). Both require the editor bearer token.
   A request body like `{"slug":"rust","target":"https://www.rust-lang.org/"}`
   creates a link. The editor rejects invalid targets and duplicate slugs.
2. `GET /rust` goes to [Redirect](src/redirect.rs). It checks the cache,
   reads PostgreSQL on a miss and caches the result for five minutes.
   It appends an event to a Redis stream before returning a 307. Failure
   to record an event returns 503.
3. [Analytics](src/analytics.rs) uses the stream ID as the primary key in
   PostgreSQL. It acknowledges the event after the insert. On restart
   the same consumer drains pending events first. Repeating an insert after
   a lost acknowledgement leaves the count unchanged.
4. The [cleanup CronJob](src/database.rs) runs on the schedule `0 3 * * *`
   and removes clicks older than 30 days. Counts reflect the retained rows.

## What the types do

The gateway asks for `Service<RedirectService>` and
`Service<ManagementService>`. Each binding reads the name and port from
that server's declaration, so neither is stated twice. The gateway
receives no database, Redis or editor credentials. Open `src/redirect.rs`
to see what the receiving service actually uses.

```rust
#[derive(Bindings)]
pub struct Redirect {
    database: Database<Reader>,
    cache: Cache,
    clicks: ClickSender,
}
```

`Database<Reader>` combines the Postgres service address with a specific
credential. `ClickSender` requests the events service and publisher key.
The same struct becomes the handler's state after Spelter connects the
clients at runtime. The [database](src/database.rs) and [Redis](src/storage.rs)
modules implement the connectors and declare the backing services.

| Workload | Credentials it receives |
| --- | --- |
| Gateway | None. It receives two service addresses. |
| Management | Writer and editor token |
| Redirect | Reader, cache user and stream publisher |
| Analytics | Click inserter and stream consumer |
| Migration | Database administrator and application role credentials |
| Cleanup | Click cleanup role |

The gateway forwards bearer headers. Having no mounted token does not
make it safe to log requests. PostgreSQL enforces [SQL privileges](src/permissions.sql).
Redis enforces separate publisher and consumer ACLs. The
[permission report](../../docs/approvals.md#what-the-policy-permits)
shows which keys reach each workload. It cannot infer database privileges
from a key name.

## Exercise recovery

```sh
SPELTER_TEST_RECOVERY=1 cargo spelter dev -- python3 ../../scripts/test_links.py
```

This stops the worker, creates a pending delivery and commits its click
without acknowledging it. After restart the test checks that the worker
acknowledges the event exactly once in the test scenario, counts no
duplicate, and can process the next click. It also checks database and
Redis permissions and starts a cleanup Job. Run
`scripts/check kubernetes` from the repository root for the full
[cluster suite](../../docs/testing.md), including a process interruption
during deployment and a retry with the same approval.

Links intentionally uses disposable storage, one logical stream consumer
and no public ingress. Nothing in its namespace is kept on removal, so a
destroyed stage takes the namespace along instead of retaining it. Replacing a database or Redis pod can lose data.
The migration Job is tied to its template. It does not repair an empty
database after storage loss. Keep this example on a dedicated test cluster.
