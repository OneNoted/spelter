use spelter_cloudflare::{queues, worker::{self, Response, Worker}};

spelter::declare! {
    pub Jobs: queues::Queue<String> = queues::Queue::new("Jobs");
    pub Consume: Worker<()> = Worker::new("Consume").handler(consume);
}

async fn consume(_: &(), _: queues::Batch<Jobs>) -> worker::Result<Response> {
    Ok(Response::ok(""))
}

fn main() {}
