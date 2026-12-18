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
    pub Publish: lambda::Function<PublishDeps, Job, String> = lambda::Function::new("Publish").handler(publish);
    pub Consume: lambda::Function<ConsumeDeps, sqs::Batch<Jobs>> = lambda::Function::new("Consume").handler(consume);
    /// Every job the consumer processed. Demo data.
    pub Archive: s3::Bucket = s3::Bucket::new("Archive").force_destroy(true);
}

#[derive(Bindings)]
pub struct PublishDeps {
    pub jobs: sqs::Send<Jobs>,
}

#[derive(Bindings)]
pub struct SubmitDeps {
    publish: lambda::Invoke<Publish>,
}

#[derive(Bindings)]
pub struct ConsumeDeps {
    archive: s3::PutObject<Archive>,
}

/// Put a job on the queue, and answer with its message ID.
pub async fn publish(deps: &PublishDeps, job: Job) -> Result<String> {
    deps.jobs.send(&job).await
}

async fn submit(deps: &SubmitDeps, request: Request) -> Result<Response<String>> {
    accept(&deps.publish, request).await
}

/// Where an accepted job goes: through the publisher, or straight to the
/// queue. Each answers with the message ID.
pub trait Outbox: Sync {
    fn put(&self, job: &Job) -> impl Future<Output = Result<String>> + Send;
}

impl Outbox for lambda::Invoke<Publish> {
    async fn put(&self, job: &Job) -> Result<String> {
        Ok(self.invoke(job).await?)
    }
}

impl Outbox for sqs::Send<Jobs> {
    async fn put(&self, job: &Job) -> Result<String> {
        self.send(job).await
    }
}

/// Turn a `POST` into a job and hand it to `outbox`.
pub async fn accept(outbox: &impl Outbox, request: Request) -> Result<Response<String>> {
    if request.method() != "POST" {
        return Ok(Response::builder().status(405).body("use POST".into())?);
    }
    let job = Job {
        body: std::str::from_utf8(request.body())?.to_owned(),
    };
    let id = outbox.put(&job).await?;
    Ok(Response::builder().status(202).body(id)?)
}

async fn consume(deps: &ConsumeDeps, batch: sqs::Batch<Jobs>) -> Result<()> {
    batch
        .process(|message| async move {
            let attempt = message.attempts;
            if message.body.body == "retry-once" && attempt == 1 {
                println!("retry {}", message.id);
                bail!("asked to be retried once");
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
    cx.add(lambda::Function::new("Submit").handler(submit));
    let consumer = cx.add(Consume);

    Ok(outputs! {
        url: queue.url,
        arn: queue.arn,
        publish: publisher.name,
        consume: consumer.name,
        role: consumer.role_name,
    })
}

/// The handlers, called natively with what each is given in memory: no
/// Lambda, no queue, no account.
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn post(body: &str) -> Request {
        lambda::lambda_http::http::Request::builder()
            .method("POST")
            .uri("/")
            .body(lambda::Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn a_submitted_job_is_published_through_the_publisher() {
        let publisher = Arc::new(PublishDeps {
            jobs: sqs::Send::memory(),
        });
        let deps = SubmitDeps {
            publish: lambda::Invoke::answering({
                let publisher = publisher.clone();
                move |job| {
                    let publisher = publisher.clone();
                    async move { publish(&publisher, job).await }
                }
            }),
        };
        let accepted = submit(&deps, post("first")).await.unwrap();
        assert_eq!(accepted.status(), 202);
        // A message ID, shaped as SQS gives one.
        assert_eq!(accepted.body().len(), 36, "{}", accepted.body());
        let sent: Vec<String> = publisher
            .jobs
            .sent()
            .into_iter()
            .map(|job| job.body)
            .collect();
        assert_eq!(sent, ["first"]);
        let refused = submit(&deps, lambda::lambda_http::http::Request::default()).await;
        assert_eq!(refused.unwrap().status(), 405);
    }

    #[tokio::test]
    async fn a_publisher_error_reaches_the_caller_as_lambda_reports_it() {
        let deps = SubmitDeps {
            publish: lambda::Invoke::answering(|_: Job| async { bail!("the queue is full") }),
        };
        let error = submit(&deps, post("first")).await.unwrap_err().to_string();
        assert!(
            error.contains(
                "the handler failed (HandlerError): Publish failed (Unhandled): the queue is full"
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_job_asking_to_be_retried_is_retried_alone() {
        let archive = s3::Memory::new();
        let deps = ConsumeDeps {
            archive: s3::PutObject::memory(&archive),
        };
        let batch = sqs::Batch::new([
            Job {
                body: "first".into(),
            },
            Job {
                body: "retry-once".into(),
            },
        ]);
        consume(&deps, batch.clone()).await.unwrap();
        assert_eq!(batch.retried(), ["1"]);
        assert_eq!(archive.get("0").as_deref(), Some(&b"first"[..]));
        assert_eq!(archive.get("1"), None);
    }
}
