//! A private Rust Worker. `cargo spelter dev` serves it in local Wrangler;
//! `cargo spelter deploy` uploads it.

use spelter::prelude::*;
use spelter_cloudflare::worker::{Request, Response, Worker};

spelter::declare! {
    /// The Worker. Give it what it needs as fields of `SiteDeps`.
    pub Site: Worker<SiteDeps> = Worker::new("Site").handler(hello);
}

/// What the Worker is given: nothing yet.
#[derive(Bindings)]
pub struct SiteDeps {}

async fn hello(_deps: &SiteDeps, _: Request) -> Result<Response> {
    Ok(Response::ok("Hello from Rust"))
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let site = cx.add(Site);
    Ok(outputs! { worker: site.name })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn says_hello() {
        let response = hello(&SiteDeps {}, Request::get("/")).await.unwrap();
        assert_eq!(response.text_body().await.unwrap(), "Hello from Rust");
    }
}
