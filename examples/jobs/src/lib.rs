//! An HTTP entry point calls a publisher. Only the publisher can send to
//! SQS. A consumer archives each job it processes.
use spelter::prelude::*;
use spelter_aws::lambda::{self, Request, Response};
use spelter_aws::{s3, sqs};

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Job {
    pub body: String,
}

spelter::declare! {
    pub Jobs: sqs::Queue<Job> = sqs::Queue::new("Jobs").visibility_timeout(180u32);
    pub Publish: lambda::Function<Publisher, Job, String> = lambda::Function::new("Publish").handler(publish);
    pub Consume: lambda::Function<Worker, sqs::Batch<Jobs>> = lambda::Function::new("Consume").handler(consume);
    /// Every job the consumer processed. Demo data.
    pub Archive: s3::Bucket = s3::Bucket::new("Archive").force_destroy(true);
}

#[derive(Bindings)]
pub struct Publisher {
    jobs: sqs::Send<Jobs>,
}

#[derive(Bindings)]
pub struct Submitter {
    publish: lambda::Invoke<Publish>,
}

#[derive(Bindings)]
pub struct Worker {
    archive: s3::PutObject<Archive>,
}

async fn publish(deps: &Publisher, job: Job) -> Result<String, lambda::Error> {
    Ok(deps.jobs.send(&job).await?)
}

async fn submit(deps: &Submitter, request: Request) -> Result<Response<String>, lambda::Error> {
    accept(&deps.publish, request).await
}

/// Where an accepted job goes: through the publisher, or straight to the
/// queue. Each answers with the message ID.
pub trait Outbox: Sync {
    fn put(&self, job: &Job) -> impl Future<Output = Result<String>> + Send;
}

impl Outbox for lambda::Invoke<Publish> {
    async fn put(&self, job: &Job) -> Result<String> {
        self.invoke(job).await
    }
}

impl Outbox for sqs::Send<Jobs> {
    async fn put(&self, job: &Job) -> Result<String> {
        self.send(job).await
    }
}

/// Turn a `POST` into a job and hand it to `outbox`.
pub async fn accept(
    outbox: &impl Outbox,
    request: Request,
) -> Result<Response<String>, lambda::Error> {
    if request.method() != "POST" {
        return Ok(Response::builder().status(405).body("use POST".into())?);
    }
    let job = Job {
        body: std::str::from_utf8(request.body())?.to_owned(),
    };
    let id = outbox.put(&job).await?;
    Ok(Response::builder().status(202).body(id)?)
}

async fn consume(deps: &Worker, batch: sqs::Batch<Jobs>) -> sqs::BatchResponse {
    batch
        .process(|message| async move {
            let attempt = message.receive_count();
            if message.body.body == "retry-once" && attempt == 1 {
                println!("retry {}", message.id);
                return Err(spelter::Error::msg("asked to be retried once"));
            }
            deps.archive.put(&message.id, message.body.body).await?;
            println!("processed {} attempt {attempt}", message.id);
            Ok(())
        })
        .await
}

pub async fn stack(cx: Scope) -> Result<spelter::Outputs> {
    let queue = cx.add(Jobs);
    let publisher = cx.add(Publish);
    cx.add(lambda::Function::new("Submit").handler(submit).url(true));
    let consumer = cx.add(Consume);

    Ok(outputs! {
        url: queue.url,
        arn: queue.arn,
        publish: publisher.name,
        consume: consumer.name,
        role: consumer.role_name,
    })
}
