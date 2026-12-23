use spelter_cloudflare::worker::{Request, Response, Worker};

async fn fetch(_: &(), _: Request) -> spelter::Result<Response> {
    Ok(Response::ok(""))
}

spelter::declare! {
    pub Api: Worker<()> = Worker::new("Api").handler(fetch).cron(spelter_cloudflare::cron!("0 * * * *"));
}

fn main() {}
