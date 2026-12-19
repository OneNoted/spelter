use spelter::prelude::*;
use spelter_cloudflare::ai;
use spelter_cloudflare::worker::{Method, Request, Response, Worker};

spelter::declare! {
    pub Inbox: Worker<InboxDeps> = Worker::new("Inbox").handler(route);
}

#[derive(Bindings)]
pub struct InboxDeps {
    pub ai: ai::Run,
}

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
