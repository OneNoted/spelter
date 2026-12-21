use spelter_cloudflare::ratelimit::{Limit, Limiter, Period};
use spelter_cloudflare::worker::{Request, Response, Worker};

pub struct Never;

impl Limit for Never {
    const LIMIT: u32 = 0;
    const PERIOD: Period = Period::Minute;
}

#[derive(spelter::Bindings)]
pub struct Deps {
    never: Limiter<Never>,
}

async fn serve(_: &Deps, _: Request) -> spelter::Result<Response> {
    Ok(Response::ok(""))
}

spelter::declare! {
    pub Api: Worker<Deps> = Worker::new("Api").handler(serve);
}

fn main() -> spelter::App {
    spelter::Stack::new("web").program(|cx| async move {
        cx.add(Api);
        Ok(())
    })
}
