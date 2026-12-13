//! An HTTP entry point calls a publisher. Only the publisher can send to SQS.
use spelter::prelude::*;
use spelter_aws::{
    lambda::{self, Build, Function},
    sqs,
};

#[derive(Default)]
pub struct Jobs;

impl Declare for Jobs {
    type Resource = sqs::Queue;

    fn declare(self, _: &StackInfo) -> sqs::Queue {
        sqs::Queue::new("Jobs").visibility_timeout(180u32)
    }
}

spelter::declare! {
    pub Publish: Function<sqs::SendMessage<Jobs>> = Function::new("Publish").events(publish);
}

async fn submit(
    publisher: &lambda::InvokeFunction<Publish>,
    request: lambda::Request,
) -> Result<lambda::Response<String>, lambda::Error> {
    if request.method() != "POST" {
        return Ok(lambda::Response::builder()
            .status(405)
            .body("use POST".into())?);
    }
    let job = std::str::from_utf8(request.body())?;
    let id: String = publisher.invoke(job).await?;
    Ok(lambda::Response::builder().status(202).body(id)?)
}

async fn publish(
    sender: &sqs::SendMessage<Jobs>,
    event: lambda::Event<String>,
) -> Result<String, lambda::Error> {
    Ok(sender.send(event.payload).await?)
}

async fn consume(
    _: &sqs::QueueEventSource<Jobs>,
    event: lambda::Event<sqs::Batch>,
) -> Result<sqs::BatchResponse, lambda::Error> {
    Ok(event
        .payload
        .process(|message| async move {
            let attempt = message
                .attributes
                .get("ApproximateReceiveCount")
                .map(String::as_str)
                .unwrap_or("1");
            if message.body == "retry-once" && attempt == "1" {
                println!("retry {}", message.message_id);
                return Err(());
            }
            println!("processed {} attempt {attempt}", message.message_id);
            Ok(())
        })
        .await)
}

pub fn declare(cx: &Scope, build: Build) -> Result<spelter::Outputs> {
    let queue = cx.add(Jobs);
    let producer = cx.add(Publish.declare(cx.info()).build(build.clone()));
    cx.bind::<Publish>(&producer)
        .add(Function::new("Submit").build(build.clone()).http(submit));
    let consumer = sqs::QueueEventSource::<Jobs>::subscribe(
        cx,
        "Delivery",
        Function::new("Consume").build(build).events(consume),
    );
    Ok(
        outputs! { url:queue.url, arn:queue.arn, publish:producer.name, consume:consumer.name, role:consumer.role_name },
    )
}
