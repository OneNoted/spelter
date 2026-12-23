use spelter::prelude::*;
use spelter_cloudflare::{cron, log, worker::Worker};

async fn tidy(_deps: &(), tick: cron::Tick) -> Result<()> {
    log!("{} fired", tick.cron);
    Ok(())
}

declare! {
    pub Tidy: Worker<()> = Worker::new("Tidy")
        .handler(tidy)
        .cron(cron!("0 3 * * *"))
        .cron(cron!("0 18 * * FRIL"));
}

fn main() {}
