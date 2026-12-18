//! A private Worker that routes support messages with Workers AI.
//!
//! In local development, and in `tests/route.rs`, the model answers from
//! the calls recorded in `ai.fixtures.json`: no account, no charges.

use spelter::prelude::*;
use spelter_cloudflare::ai;
use spelter_cloudflare::worker::{Method, Request, Response, Worker};

spelter::declare! {
    /// The Worker that routes messages. It has no public address.
    pub Inbox: Worker<InboxDeps> = Worker::new("Inbox").handler(route);
}

/// What the Worker is given: Workers AI.
#[derive(Bindings)]
pub struct InboxDeps {
    pub ai: ai::Run,
}

/// `POST` a message and get back where it should go.
pub async fn route(deps: &InboxDeps, request: Request) -> Result<Response> {
    if request.method() != Method::POST {
        return Ok(Response::ok(
            "POST a message such as 'I need a receipt' to route it.",
        ));
    }
    let message = request.text().await?;
    if message.trim().is_empty() || message.len() > 2000 {
        return Ok(Response::error("Send a message of up to 2000 bytes", 400));
    }
    let route = deps
        .ai
        .model("@cf/cloudflare/clef-flash")
        .choose(
            &message,
            "Where should we send this support request?",
            &[
                ("billing", "Payments and receipts"),
                ("bug", "Something broke"),
                ("question", "General help"),
            ],
        )
        .await?;
    Ok(Response::ok(route.choice))
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let inbox = cx.add(Inbox);
    Ok(outputs! { worker: inbox.name })
}
