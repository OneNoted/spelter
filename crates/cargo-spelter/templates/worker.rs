use spelter::prelude::*;
use spelter_cloudflare::worker::{Request, Response, Worker};

spelter::declare! {
    pub Site: Worker<SiteDeps> = Worker::new("Site").handler(hello);
}

#[derive(Bindings)]
pub struct SiteDeps {}

async fn hello(_deps: &SiteDeps, _: Request) -> Result<Response> {
    Ok(Response::ok("Hello from Rust"))
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let site = cx.add(Site);
    Ok(outputs! { worker: site.name, url: site.url })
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
