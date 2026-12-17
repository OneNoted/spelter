use spelter_cloudflare::{cron, worker::{self, Worker}};

async fn tick(_: &(), _: cron::Tick) -> worker::Result<()> {
    Ok(())
}

spelter::declare! {
    pub Tidy: Worker<()> = Worker::new("Tidy").handler(tick).cron("0 * * * *").public();
}

fn main() {}
