use spelter_cloudflare::worker::{Request, Response, Worker};

async fn fetch(_: &(), _: Request) -> spelter::Result<Response> {
    Ok(Response::ok(""))
}

spelter::declare! {
    pub Api: Worker<()> = Worker::new("Api").handler(fetch).batch_size(10);
}

fn main() {}
