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

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Job {
    pub body: String,
}

lambda::rpc! {
    pub Publish: sqs::SendMessage<Jobs> = publish(Job) -> String;
}

/// The stack chooses whether a job goes through the publisher or straight to SQS.
pub async fn submit<P: EventSink<Job, Receipt = String>>(
    publisher: &P,
    request: lambda::Request,
) -> Result<lambda::Response<String>, lambda::Error> {
    if request.method() != "POST" {
        return Ok(lambda::Response::builder()
            .status(405)
            .body("use POST".into())?);
    }
    let job = Job {
        body: std::str::from_utf8(request.body())?.to_owned(),
    };
    let id = publisher.emit(job).await?;
    Ok(lambda::Response::builder().status(202).body(id)?)
}

async fn publish(
    sender: &sqs::SendMessage<Jobs>,
    event: lambda::Event<Job>,
) -> Result<String, lambda::Error> {
    Ok(sender.emit(event.payload).await?)
}

async fn consume(
    _: &sqs::QueueEventSource<Jobs>,
    event: lambda::Event<sqs::Batch>,
) -> Result<sqs::BatchResponse, lambda::Error> {
    Ok(event
        .payload
        .process(|message| async move {
            let job: Job = message.json().map_err(|_| ())?;
            let attempt = message
                .attributes
                .get("ApproximateReceiveCount")
                .map(String::as_str)
                .unwrap_or("1");
            if job.body == "retry-once" && attempt == "1" {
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
    cx.bind::<Publish>(&producer).add(
        Function::new("Submit")
            .build(build.clone())
            .http(submit::<lambda::InvokeFunction<Publish>>),
    );
    let consumer = sqs::QueueEventSource::<Jobs>::subscribe(
        cx,
        "Delivery",
        Function::new("Consume").build(build).events(consume),
    );
    Ok(
        outputs! { url:queue.url, arn:queue.arn, publish:producer.name, consume:consumer.name, role:consumer.role_name },
    )
}
