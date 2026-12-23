use spelter_cloudflare::{cron, worker::Worker};

async fn tick(_: &(), _: cron::Tick) -> spelter::Result<()> {
    Ok(())
}

spelter::declare! {
    pub Plain: Worker<()> = Worker::new("Plain").handler(tick).cron("0 3 * * *");
    pub Zoned: Worker<()> = Worker::new("Zoned")
        .handler(tick)
        .cron(cron!("0 3 * * *", "Europe/Stockholm"));
}

fn main() {}
