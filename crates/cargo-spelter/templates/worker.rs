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
