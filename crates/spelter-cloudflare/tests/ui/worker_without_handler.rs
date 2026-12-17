use spelter_cloudflare::worker::Worker;

spelter::declare! {
    pub Idle: Worker<()> = Worker::new("Idle");
}

fn main() {}
