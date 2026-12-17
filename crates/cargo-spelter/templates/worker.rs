//! A private Rust Worker. `cargo spelter dev` serves it in local Wrangler;
//! `cargo spelter deploy` uploads it.

use spelter::prelude::*;
use spelter_cloudflare::worker::{self, Request, Response, Worker};

async fn hello(_: &(), _: Request) -> worker::Result<Response> {
    Ok(Response::ok("Hello from Rust"))
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let site = cx.add(Worker::new("Site").handler(hello));
    Ok(outputs! { worker: site.name })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn says_hello() {
        let response = hello(&(), Request::get("/")).await.unwrap();
        assert_eq!(response.text_body().await.unwrap(), "Hello from Rust");
    }
}
