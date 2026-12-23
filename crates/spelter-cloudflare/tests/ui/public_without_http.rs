use spelter_cloudflare::{cron, worker::{Worker}};

async fn tick(_: &(), _: cron::Tick) -> spelter::Result<()> {
    Ok(())
}

spelter::declare! {
    pub Tidy: Worker<()> = Worker::new("Tidy").handler(tick).cron(spelter_cloudflare::cron!("0 * * * *")).public();
}

fn main() {}
