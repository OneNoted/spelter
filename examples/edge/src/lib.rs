//! Notes at the edge. A public gateway forwards every request to a private
//! API, which keeps notes in KV and announces each change on a queue. The
//! API also consumes that queue: for every change it writes a receipt,
//! keeps a copy of the note in R2 and records the change in D1. Every
//! night it counts what changed.
//!
//! Nothing here names a namespace ID, a queue name or a binding: each
//! field of a struct of capabilities is the binding and the client. The
//! stack adds only the gateway; the API comes with it, because the gateway
//! names it, and the stores come with the API.

use spelter::prelude::*;
use spelter_cloudflare::worker::{self, Method, Request, Response, Service, Worker};
use spelter_cloudflare::{cron, d1, kv, log, queues, r2};

/// What the API announces when a note changes.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Change {
    key: String,
}

spelter::declare! {
    /// The notes, by name.
    pub Notes: kv::Namespace = kv::Namespace::new("Notes");
    /// A receipt for every change the consumer has processed.
    pub Receipts: kv::Namespace = kv::Namespace::new("Receipts");
    /// One message per saved note.
    pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
    /// The last processed version of every note.
    pub Archive: r2::Bucket = r2::Bucket::new("Archive");
    /// When each change was processed, and each nightly count.
    pub History: d1::Database = d1::Database::new("History");
    /// The private API. Only the gateway can reach it.
    pub Api: Worker<ApiDeps> = Worker::new("Api")
        .handler(fetch)
        .handler(consume)
        .max_retries(5)
        .handler(nightly)
        .cron("0 3 * * *");
}

/// What the API is given.
#[derive(Bindings)]
pub struct ApiDeps {
    notes: kv::Store<Notes>,
    receipts: kv::Store<Receipts>,
    changes: queues::Send<Changes>,
    archive: r2::Objects<Archive>,
    history: d1::Sql<History>,
}

/// What the gateway is given: the API, and nothing else.
#[derive(Bindings)]
pub struct GatewayDeps {
    api: Service<Api>,
}

/// The rows the API's history keeps.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS history (kind TEXT NOT NULL, key TEXT NOT NULL)";

/// How many rows of the history are of this kind.
async fn count(history: &d1::Sql<History>, kind: &str) -> worker::Result<u64> {
    #[derive(serde::Deserialize)]
    struct Count {
        n: u64,
    }
    history.execute(SCHEMA, &[]).await?;
    let row: Option<Count> = history
        .first(
            "SELECT count(*) AS n FROM history WHERE kind = ?1",
            &[kind.into()],
        )
        .await?;
    Ok(row.map_or(0, |row| row.n))
}

/// `PUT /name` saves a note and `GET /name` reads it. `GET /processed/name`
/// says whether the consumer has seen its change, `GET /archive/name`
/// reads its archived copy, and `GET /history` counts the changes and the
/// nightly runs.
async fn fetch(deps: &ApiDeps, request: Request) -> worker::Result<Response> {
    let key = request.path().trim_start_matches('/').to_owned();
    if request.method() != Method::GET && request.method() != Method::PUT {
        return Ok(Response::error("use GET or PUT", 405));
    }
    let read_only = request.method() == Method::GET;
    if let Some(name) = key.strip_prefix("processed/").filter(|_| read_only) {
        return Ok(match deps.receipts.get(name).await? {
            Some(receipt) => Response::ok(receipt),
            None => Response::error("pending", 404),
        });
    }
    if let Some(name) = key.strip_prefix("archive/").filter(|_| read_only) {
        return Ok(match deps.archive.get_text(name).await? {
            Some(note) => Response::ok(note),
            None => Response::error("not archived", 404),
        });
    }
    if key == "history" && read_only {
        let changes = count(&deps.history, "change").await?;
        let nightly = count(&deps.history, "nightly").await?;
        return Ok(Response::ok(format!(
            "{changes} changes, {nightly} nightly runs"
        )));
    }
    if key.is_empty() {
        return Ok(Response::error("name a note", 400));
    }
    if read_only {
        return Ok(match deps.notes.get(&key).await? {
            Some(note) => Response::ok(note),
            None => Response::error("missing", 404),
        });
    }
    let text = request.text().await?;
    deps.notes.put(&key, text).await?;
    deps.changes.send(&Change { key }).await?;
    Ok(Response::ok("saved"))
}

/// For every change: archive the note, record the change, and write a
/// receipt.
async fn consume(deps: &ApiDeps, batch: queues::Batch<Changes>) -> worker::Result<()> {
    deps.history.execute(SCHEMA, &[]).await?;
    for message in batch.messages() {
        let message = message?;
        let key = &message.body.key;
        log!("{key} changed");
        if let Some(note) = deps.notes.get(key).await? {
            deps.archive.put(key, note).await?;
        }
        deps.history
            .execute(
                "INSERT INTO history (kind, key) VALUES ('change', ?1)",
                &[key.into()],
            )
            .await?;
        deps.receipts.put(key, "yes").await?;
        message.ack();
    }
    Ok(())
}

/// Every night: count the notes.
async fn nightly(deps: &ApiDeps, tick: cron::Tick) -> worker::Result<()> {
    let notes = deps.notes.list("").await?.len();
    log!("{notes} notes at {}", tick.cron);
    deps.history.execute(SCHEMA, &[]).await?;
    deps.history
        .execute(
            "INSERT INTO history (kind, key) VALUES ('nightly', ?1)",
            &[notes.to_string().into()],
        )
        .await?;
    Ok(())
}

/// The public entry point. Its home page is the API's history, asked for
/// by path alone: a service binding needs no host.
async fn gateway(deps: &GatewayDeps, request: Request) -> worker::Result<Response> {
    if request.path() == "/" && request.method() == Method::GET {
        return deps.api.fetch(Request::get("/history")).await;
    }
    deps.api.fetch(request).await
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let gateway = cx.add(Worker::new("Gateway").handler(gateway).public());
    Ok(outputs! { url: gateway.url })
}

/// The handlers, called natively with their capabilities in memory.
#[cfg(test)]
mod tests {
    use super::*;

    fn api() -> ApiDeps {
        ApiDeps {
            notes: kv::Store::memory(),
            receipts: kv::Store::memory(),
            changes: queues::Send::memory(),
            archive: r2::Objects::memory(),
            history: d1::Sql::memory(),
        }
    }

    async fn text(response: worker::Result<Response>) -> String {
        response.unwrap().text_body().await.unwrap()
    }

    #[tokio::test]
    async fn a_saved_note_is_announced_and_its_change_processed() {
        let deps = api();
        let saved = fetch(&deps, Request::put("/shopping", "milk")).await;
        assert_eq!(text(saved).await, "saved");
        assert_eq!(
            text(fetch(&deps, Request::get("/shopping")).await).await,
            "milk"
        );
        let sent = deps.changes.sent();
        assert_eq!(
            sent,
            [Change {
                key: "shopping".into()
            }]
        );

        // The queue delivers what was sent.
        consume(&deps, queues::Batch::new(sent)).await.unwrap();
        let processed = fetch(&deps, Request::get("/processed/shopping")).await;
        assert_eq!(text(processed).await, "yes");
        let archived = fetch(&deps, Request::get("/archive/shopping")).await;
        assert_eq!(text(archived).await, "milk");

        nightly(&deps, cron::Tick::new("0 3 * * *", 0.0))
            .await
            .unwrap();
        let history = fetch(&deps, Request::get("/history")).await;
        assert_eq!(text(history).await, "1 changes, 1 nightly runs");
    }

    #[tokio::test]
    async fn the_gateway_forwards_to_the_api() {
        let api = std::rc::Rc::new(api());
        let gateway_deps = GatewayDeps {
            api: Service::answering(move |request| {
                let api = api.clone();
                async move { fetch(&api, request).await }
            }),
        };
        let missing = gateway(&gateway_deps, Request::get("/nothing")).await;
        assert_eq!(missing.unwrap().into_inner().status(), 404);
        // The home page asks the API by path alone, and the API sees the
        // URL a Worker would.
        assert_eq!(
            text(gateway(&gateway_deps, Request::get("/")).await).await,
            "0 changes, 0 nightly runs"
        );
        let refused = gateway(&gateway_deps, Request::delete("/shopping")).await;
        assert_eq!(refused.unwrap().into_inner().status(), 405);
    }
}
