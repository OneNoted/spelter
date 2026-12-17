use spelter_cloudflare::worker::{self, Request, Response, Worker};

async fn one(_: &(), _: Request) -> worker::Result<Response> {
    Ok(Response::ok("one"))
}

async fn two(_: &(), _: Request) -> worker::Result<Response> {
    Ok(Response::ok("two"))
}

spelter::declare! {
    pub Api: Worker<()> = Worker::new("Api").handler(one).handler(two);
}

fn main() {}
