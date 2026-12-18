use spelter_cloudflare::worker::{Request, Response, Worker};

spelter::declare! {
    pub Api: Worker<()> = Worker::new("Api").handler(fetch);
}

/// A handler returns `spelter::Result`, as on every host.
async fn fetch(_deps: &(), _: Request) -> Result<Response, std::io::Error> {
    Ok(Response::ok(""))
}

fn main() {}
