//! A queue consumer answers with the messages to retry, not with text.

use spelter_aws::{lambda, sqs};

spelter::declare! {
    Jobs: sqs::Queue<String> = sqs::Queue::new("Jobs");
}

async fn consume(_: &(), batch: sqs::Batch<Jobs>) -> String {
    format!("{} messages", batch.len())
}

fn main() {
    let _ = lambda::Function::new("Consume").handler(consume);
}
