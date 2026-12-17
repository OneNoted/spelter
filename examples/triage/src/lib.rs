use spelter_worker::{Ai, Worker};

#[derive(Worker)]
pub struct Inbox {
    pub ai: Ai,
}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Inbox {
    async fn fetch(
        &self,
        mut request: worker::Request,
        _: worker::Context,
    ) -> worker::Result<worker::Response> {
        use worker::{Method, Response};

        if request.method() != Method::Post {
            return Response::ok("POST a message such as 'I need a receipt' to route it.");
        }
        let message = request.text().await?;
        if message.trim().is_empty() || message.len() > 2000 {
            return Response::error("Send a message of up to 2000 bytes", 400);
        }
        let model = self.ai.model("@cf/cloudflare/clef-flash");
        let route = model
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
        Response::ok(route.choice)
    }
}
