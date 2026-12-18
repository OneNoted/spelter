use spelter_cloudflare::{queues, worker::{Worker}};

async fn one(_: &(), _: queues::Batch<Jobs>) -> spelter::Result<()> {
    Ok(())
}

async fn two(_: &(), _: queues::Batch<Jobs>) -> spelter::Result<()> {
    Ok(())
}

spelter::declare! {
    pub Jobs: queues::Queue<String> = queues::Queue::new("Jobs");
    pub Consume: Worker<()> = Worker::new("Consume").handler(one).handler(two);
}

fn main() {}
