use spelter_cloudflare::{cron::Tick, worker::{Worker}};

async fn one(_: &(), _: Tick) -> spelter::Result<()> {
    Ok(())
}

async fn two(_: &(), _: Tick) -> spelter::Result<()> {
    Ok(())
}

spelter::declare! {
    pub Nightly: Worker<()> = Worker::new("Nightly").handler(one).handler(two).cron(spelter_cloudflare::cron!("0 3 * * *"));
}

fn main() {}
