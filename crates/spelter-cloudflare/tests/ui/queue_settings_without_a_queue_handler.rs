use spelter_cloudflare::worker::{self, Request, Response, Worker};

async fn fetch(_: &(), _: Request) -> worker::Result<Response> {
    Ok(Response::ok(""))
}

spelter::declare! {
    pub Api: Worker<()> = Worker::new("Api").handler(fetch).batch_size(10);
}

fn main() {}
