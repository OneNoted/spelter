# Links

[The stack](src/lib.rs) runs a URL shortener with an authenticated editor,
public redirects and an asynchronous counter. All six Rust workloads share
one image. Even a gateway edit can rerun the [migration Job](src/database.rs)
before services start. Use [another binary](../../docs/kubernetes.md#the-image)
for independent releases.

## Run it

With the [launcher](../../README.md#try-it) and [local tools](../../docs/kubernetes.md#local-development),
run this from the repository root.

```sh
scripts/check kubernetes
```

The [cluster suite](../../scripts/test_kubernetes.py) interrupts deployment
and retries the same approval. Its [HTTP test](../../scripts/test_links.py)
gets the generated editor token from the cluster, checks both redirects
and counts, exercises database and Redis permissions and runs cleanup.

## Follow one click

[Gateway](src/gateway.rs) has no mounted editor credential but forwards
bearer headers; never log them. [Management](src/management.rs) checks the
token. [Redirect](src/redirect.rs) queues each click before returning 307,
and answers 503 if the enqueue fails. [SQL privileges](src/permissions.sql) and
[Redis ACLs](src/storage.rs) separate readers, writers, publishers and
consumers. A [key route](../../docs/approvals.md#what-the-policy-permits)
cannot prove those privileges.

## Exercise recovery

The suite stops the single consumer and commits a pending event without
acknowledging it. [Analytics](src/analytics.rs) drains pending deliveries
first on restart. The stream ID prevents double counting. Cleanup drops
clicks older than 30 days, so counts cover only retained rows.

Use a dedicated test cluster:

- There is no public ingress.
- Removing the namespace destroys everything in it.
- Even replacing a database or Redis pod can lose data.
- An unchanged migration Job will not rebuild an empty database.
