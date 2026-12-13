//! Standard SQS queues, producers and Lambda consumers.
use std::marker::PhantomData;

use serde::{Deserialize, Serialize};
use spelter::{Grant, prelude::*};

use crate::Aws;
use crate::iam::Statement;
use crate::lambda::{self, Function};

#[cfg(not(spelter_function))]
mod deploy;

#[spelter::attrs]
pub struct QueueAttrs {
    pub name: String,
    pub arn: String,
    pub url: String,
    pub visibility_timeout: u32,
}

#[spelter::resource("AWS.SQS.Queue", attrs=QueueAttrs, provider=Aws)]
pub struct Queue {
    /// Omit for a unique name per generation.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Seconds before an unacknowledged message becomes visible again.
    pub visibility_timeout: Option<u32>,
}

/// The ability to publish a message to exactly one queue.
pub struct SendMessage<Q> {
    client: aws_sdk_sqs::Client,
    url: String,
    marker: PhantomData<fn() -> Q>,
}

impl<Q: Declare<Resource = Queue> + Default + 'static> Bindings<Function> for SendMessage<Q> {
    type Wiring = String;
    fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
        let queue = cx.resolve::<Q>();
        Ok(Grant::new("AWS.SQS.SendMessage", &queue.url)
            .may("send to", &queue)
            .allow(Statement::allow(["sqs:SendMessage"], [&queue.arn])))
    }
    async fn connect(url: String, env: &lambda::Env) -> Result<Self> {
        Ok(Self {
            client: aws_sdk_sqs::Client::new(env.config()),
            url,
            marker: PhantomData,
        })
    }
}

impl<Q> SendMessage<Q> {
    /// Send a string body, returning the assigned message ID.
    pub async fn send(&self, body: impl Into<String>) -> Result<String> {
        let sent = self
            .client
            .send_message()
            .queue_url(&self.url)
            .message_body(body)
            .send()
            .await
            .map_err(|error| crate::aws::describe(&error))?;
        sent.message_id()
            .map(str::to_owned)
            .ok_or_else(|| spelter::Error::msg("SQS omitted the message id"))
    }
}

/// A queue as an event source, granting the Lambda poller access to that queue.
pub struct QueueEventSource<Q>(PhantomData<fn() -> Q>);

impl<Q: Declare<Resource = Queue> + Default + 'static> Bindings<Function> for QueueEventSource<Q> {
    type Wiring = String;
    fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
        let queue = cx.resolve::<Q>();
        Ok(Grant::new("AWS.SQS.QueueEventSource", &queue.arn)
            .may("consume", &queue)
            .allow(Statement::allow(
                [
                    "sqs:ReceiveMessage",
                    "sqs:DeleteMessage",
                    "sqs:GetQueueAttributes",
                ],
                [&queue.arn],
            )))
    }
    async fn connect(_: String, _: &lambda::Env) -> Result<Self> {
        Ok(Self(PhantomData))
    }
}

impl<Q: Declare<Resource = Queue> + Default + 'static> QueueEventSource<Q> {
    /// Declare the queue, the consumer with its poll permissions and the
    /// mapping which enables partial batch responses.
    pub fn subscribe(cx: &Scope, id: &str, function: Function<Self>) -> Handle<Function<Self>> {
        let queue = cx.resolve::<Q>();
        let handler = cx.add(function);
        cx.add(Subscription::new(id, &queue.arn, &handler.arn));
        handler
    }
}

#[spelter::attrs]
pub struct SubscriptionAttrs {
    #[serde(default)]
    pub queue_arn: String,
    #[serde(default)]
    pub function_arn: String,
    pub uuid: String,
    pub batch_size: u32,
    pub partial_failures: bool,
}

#[spelter::resource("AWS.Lambda.EventSourceMapping", attrs=SubscriptionAttrs, provider=Aws)]
pub struct Subscription {
    #[prop(required, immutable)]
    pub queue_arn: String,
    #[prop(required, immutable)]
    pub function_arn: String,
    /// Number of messages per invocation, from 1 through 10.
    pub batch_size: Option<u32>,
}

/// The part of an SQS record needed to process and acknowledge a message.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub message_id: String,
    pub body: String,
    #[serde(default)]
    pub attributes: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Batch {
    #[serde(rename = "Records")]
    pub records: Vec<Message>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchResponse {
    pub batch_item_failures: Vec<Failure>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    pub item_identifier: String,
}

impl Batch {
    /// Process every standard-queue record. Lambda retries only the IDs
    /// returned here when the mapping enables partial batch responses.
    pub async fn process<F, Fut, E>(self, mut run: F) -> BatchResponse
    where
        F: FnMut(Message) -> Fut,
        Fut: Future<Output = std::result::Result<(), E>>,
    {
        let mut batch_item_failures = vec![];
        for record in self.records {
            let item_identifier = record.message_id.clone();
            if run(record).await.is_err() {
                batch_item_failures.push(Failure { item_identifier });
            }
        }
        BatchResponse {
            batch_item_failures,
        }
    }
}
