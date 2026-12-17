//! Notes at the edge. A public gateway forwards every request to a private
//! API, which keeps notes in KV and announces each change on a queue. The
//! API also consumes that queue and writes a receipt for every change.
//!
//! Nothing here names a namespace ID, a queue name or a binding: each
//! field of a struct of capabilities is the binding and the client.

use spelter::prelude::*;
use spelter_cloudflare::kv;
use spelter_cloudflare::queues;
use spelter_cloudflare::worker::{self, Method, Request, Response, Service, Worker};

/// What the API announces when a note changes.
#[derive(serde::Serialize, serde::Deserialize)]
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
    /// The private API. Only the gateway can reach it.
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(fetch).handler(consume);
}

/// What the API is given.
#[derive(Bindings)]
pub struct ApiDeps {
    notes: kv::Store<Notes>,
    receipts: kv::Store<Receipts>,
    changes: queues::Send<Changes>,
}

/// What the gateway is given: the API, and nothing else.
#[derive(Bindings)]
pub struct GatewayDeps {
    api: Service<Api>,
}

/// `PUT /name` saves a note, `GET /name` reads it, and
/// `GET /processed/name` says whether the consumer has seen its change.
async fn fetch(deps: &ApiDeps, request: Request) -> worker::Result<Response> {
    let key = request.path().trim_start_matches('/').to_owned();
    if let Some(name) = key.strip_prefix("processed/") {
        if request.method() != Method::GET {
            return Ok(Response::error("read only", 405));
        }
        return Ok(match deps.receipts.get(name).text().await? {
            Some(receipt) => Response::ok(receipt),
            None => Response::error("pending", 404),
        });
    }
    if key.is_empty() {
        return Ok(Response::error("name a note", 400));
    }
    match request.method().clone() {
        Method::PUT => {
            let text = request.text().await?;
            deps.notes.put(&key, text)?.execute().await?;
            deps.changes.send(&Change { key }).await?;
            Ok(Response::ok("saved"))
        }
        Method::GET => Ok(match deps.notes.get(&key).text().await? {
            Some(note) => Response::ok(note),
            None => Response::error("missing", 404),
        }),
        _ => Ok(Response::error("use GET or PUT", 405)),
    }
}

/// Write a receipt for every change.
async fn consume(deps: &ApiDeps, batch: queues::Batch<Changes>) -> worker::Result<()> {
    for message in batch.messages() {
        let message = message?;
        deps.receipts
            .put(&message.body.key, "yes")?
            .execute()
            .await?;
        message.ack();
    }
    Ok(())
}

/// The public entry point.
async fn gateway(deps: &GatewayDeps, request: Request) -> worker::Result<Response> {
    deps.api.fetch(request).await
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    cx.add(Api);
    let gateway = cx.add(Worker::new("Gateway").handler(gateway).public());
    Ok(outputs! { url: gateway.url })
}
