use spelter_cloudflare::{queues, worker::{self, Worker}};

async fn one(_: &(), _: queues::Batch<Jobs>) -> worker::Result<()> {
    Ok(())
}

async fn two(_: &(), _: queues::Batch<Jobs>) -> worker::Result<()> {
    Ok(())
}

spelter::declare! {
    pub Jobs: queues::Queue<String> = queues::Queue::new("Jobs");
    pub Consume: Worker<()> = Worker::new("Consume").handler(one).handler(two);
}

fn main() {}
