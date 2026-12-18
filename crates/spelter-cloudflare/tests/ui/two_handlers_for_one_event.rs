use spelter_cloudflare::worker::{Request, Response, Worker};

async fn one(_: &(), _: Request) -> spelter::Result<Response> {
    Ok(Response::ok("one"))
}

async fn two(_: &(), _: Request) -> spelter::Result<Response> {
    Ok(Response::ok("two"))
}

spelter::declare! {
    pub Api: Worker<()> = Worker::new("Api").handler(one).handler(two);
}

fn main() {}
