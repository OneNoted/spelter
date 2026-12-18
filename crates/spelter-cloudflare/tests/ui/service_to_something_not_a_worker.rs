use spelter::Bindings;
use spelter_cloudflare::{kv, worker::{self, Request, Response, Worker}};

spelter::declare! {
    pub Notes: kv::Namespace = kv::Namespace::new("Notes");
}

/// A service binding names a Worker, not a namespace.
#[derive(Bindings)]
pub struct Deps {
    notes: worker::Service<Notes>,
}

async fn fetch(_: &Deps, _: Request) -> spelter::Result<Response> {
    Ok(Response::ok(""))
}

spelter::declare! {
    pub Api: Worker<Deps> = Worker::new("Api").handler(fetch);
}

fn main() {}
