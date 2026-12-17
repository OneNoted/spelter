use spelter_cloudflare::{queues, worker::{self, Worker}};

async fn jobs(_: &(), _: queues::Batch<Jobs>) -> worker::Result<()> {
    Ok(())
}

async fn mail(_: &(), _: queues::Batch<Mail>) -> worker::Result<()> {
    Ok(())
}

spelter::declare! {
    pub Jobs: queues::Queue<String> = queues::Queue::new("Jobs");
    pub Mail: queues::Queue<String> = queues::Queue::new("Mail");
    pub Failed: queues::Queue<String> = queues::Queue::new("Failed");
    pub Consume: Worker<()> = Worker::new("Consume")
        .handler(jobs)
        .batch_size(50)
        .dead_letter_queue::<Failed>()
        .handler(mail)
        .max_retries(3);
}

fn main() {}
