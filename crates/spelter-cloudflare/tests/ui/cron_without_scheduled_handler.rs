use spelter_cloudflare::worker::{self, Request, Response, Worker};

async fn fetch(_: &(), _: Request) -> worker::Result<Response> {
    Ok(Response::ok(""))
}

spelter::declare! {
    pub Api: Worker<()> = Worker::new("Api").handler(fetch).cron("0 * * * *");
}

fn main() {}
