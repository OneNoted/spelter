use spelter::prelude::*;
use spelter_cloudflare::log;
use spelter_cloudflare::queues::{Batch, Queue};
use spelter_cloudflare::worker::{Request, Response, Worker};
use spelter_cloudflare::workflows::{
    Change, Event, On, Run, Status, Step, Subscription, Workflow, Workflows,
};

declare! {
    pub Shop: Worker<ShopDeps> = Worker::new("Shop").handler(serve).runs::<Refund>();
    pub Runs: Queue<Run<Refund>> = Queue::new("Runs");
    pub Failed: Subscription = |cx: &Scope| {
        Subscription::of::<Refund, Shop, Runs>(cx, "Failed", [Change::Errored, Change::Terminated])
    };
    pub Watch: Worker<WatchDeps> = Worker::new("Watch").handler(watch);
}

pub async fn program(cx: Scope) -> Result<()> {
    cx.add(Failed);
    cx.add(Watch);
    Ok(())
}

#[derive(Bindings)]
pub struct ShopDeps {
    refunds: Workflows<Refund>,
}

async fn serve(deps: &ShopDeps, request: Request) -> Result<Response> {
    deps.refunds.start(&request.path().to_owned()).await?;
    Ok(Response::ok("on its way"))
}

pub struct Refund;

impl Workflow for Refund {
    const NAME: &'static str = "Refund";
    type Given = ShopDeps;
    type Params = String;
    type Output = ();

    async fn run(_: &ShopDeps, order: Event<String>, step: &Step<Self>) -> Result<()> {
        step.run("pay back", || pay_back(&order.params)).await
    }
}

async fn pay_back(order: &str) -> Result<()> {
    Err(spelter::Error::invalid(format!("{order} was never paid")))
}

#[derive(Bindings)]
pub struct WatchDeps {
    refunds: Workflows<Refund, On<Shop>>,
}

async fn watch(deps: &WatchDeps, runs: Batch<Runs>) -> Result<()> {
    runs.process(|run| async move {
        let id = &run.body.instance;
        match deps.refunds.get(id).await?.status().await? {
            Status::Errored(why) => log!("the refund {id} failed: {why}"),
            _ => log!("the refund {id} is {:?}", run.body.change),
        }
        Ok(())
    })
    .await
}

fn main() {}
