use spelter::prelude::*;
use spelter_cloudflare::queues::Queue;
use spelter_cloudflare::worker::{Request, Response, Worker};
use spelter_cloudflare::workflows::{Change, Event, Step, Subscription, Workflow};

declare! {
    pub Shop: Worker<()> = Worker::new("Shop").handler(serve).runs::<Refund>();
    pub Jobs: Queue<String> = Queue::new("Jobs");
    pub Failed: Subscription = |cx: &Scope| {
        Subscription::of::<Refund, Shop, Jobs>(cx, "Failed", [Change::Errored])
    };
}

async fn serve(_: &(), _: Request) -> Result<Response> {
    Ok(Response::ok(""))
}

pub struct Refund;

impl Workflow for Refund {
    const NAME: &'static str = "Refund";
    type Given = ();
    type Params = ();
    type Output = ();

    async fn run(_: &(), _: Event<()>, _: &Step<Self>) -> Result<()> {
        Ok(())
    }
}

fn main() {}
