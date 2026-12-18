use spelter_cloudflare::{cron::Tick, worker::{self, Worker}};

async fn one(_: &(), _: Tick) -> worker::Result<()> {
    Ok(())
}

async fn two(_: &(), _: Tick) -> worker::Result<()> {
    Ok(())
}

spelter::declare! {
    pub Nightly: Worker<()> = Worker::new("Nightly").handler(one).handler(two).cron("0 3 * * *");
}

fn main() {}
