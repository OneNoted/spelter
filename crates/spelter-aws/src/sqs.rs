//! SQS standard queues that carry one message type, the capability to send
//! to one, and Lambda functions that consume one.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_aws::{lambda, sqs};
//!
//! #[derive(serde::Serialize, serde::Deserialize)]
//! pub struct Job {
//!     pub body: String,
//! }
//!
//! declare! {
//!     pub Jobs: sqs::Queue<Job> = sqs::Queue::new("Jobs");
//!     pub Consume: lambda::Function<(), sqs::Batch<Jobs>> =
//!         lambda::Function::new("Consume").handler(consume);
//! }
//!
//! async fn consume(_: &(), batch: sqs::Batch<Jobs>) -> sqs::BatchResponse {
//!     batch
//!         .process(|message| async move {
//!             println!("{}", message.body.body);
//!             Ok::<_, lambda::Error>(())
//!         })
//!         .await
//! }
//! ```
//!
//! Adding `Consume` declares the queue's event source mapping beside it
//! and lets its role poll and delete from `Jobs`. A producer holds
//! [`Send<Jobs>`](Send), whose `send` takes a `&Job`.
use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;

use lambda_runtime::Diagnostic;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use spelter::futures::future::LocalBoxFuture;
use spelter::{Data, Declaration, Given, Grant, prelude::*};

use crate::Aws;
use crate::iam::Statement;
use crate::lambda::{self, Answer, Function, Respond, Trigger};

#[cfg(not(spelter_function))]
mod deploy;

/// What a deployed queue reports.
#[spelter::attrs]
pub struct QueueAttrs {
    pub name: String,
    pub arn: String,
    pub url: String,
    pub visibility_timeout: u32,
}

/// An SQS standard queue whose messages are `T`, as JSON.
///
/// ```
/// use spelter_aws::sqs;
///
/// #[derive(serde::Serialize, serde::Deserialize)]
/// pub struct Job {
///     pub body: String,
/// }
///
/// spelter::declare! {
///     pub Jobs: sqs::Queue<Job> = sqs::Queue::new("Jobs").visibility_timeout(180u32);
/// }
/// ```
pub struct Queue<T> {
    declaration: Declaration,
    message: PhantomData<fn() -> T>,
}

/// The props of a [`Queue`] as its provider reads them.
#[derive(Clone, Debug, Deserialize)]
pub struct QueueProps {
    /// Omit for a unique name per generation.
    #[serde(default)]
    pub name: Option<String>,
    /// Seconds before an unacknowledged message becomes visible again.
    #[serde(default)]
    pub visibility_timeout: Option<u32>,
}

impl<T> Queue<T> {
    /// Declare an `AWS.SQS.Queue` with this ID: its name within the stack.
    pub fn new(id: impl Into<String>) -> Self {
        Queue {
            declaration: Declaration::new(id),
            message: PhantomData,
        }
    }

    /// Omit for a unique name per generation. Changing it replaces the queue.
    pub fn name(mut self, name: impl Into<Input<String>>) -> Self {
        self.declaration.set::<String>("name", name);
        self
    }

    /// Seconds before an unacknowledged message becomes visible again.
    /// Give a consumer at least its timeout.
    pub fn visibility_timeout(mut self, seconds: impl Into<Input<u32>>) -> Self {
        self.declaration.set::<u32>("visibility_timeout", seconds);
        self
    }
}

impl<T> Clone for Queue<T> {
    fn clone(&self) -> Self {
        Queue {
            declaration: self.declaration.clone(),
            message: PhantomData,
        }
    }
}

impl<T> std::fmt::Debug for Queue<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.declaration.fmt(f)
    }
}

impl<T: 'static> Resource for Queue<T> {
    const TYPE: &'static str = "AWS.SQS.Queue";
    const ORIGIN: &'static str = env!("CARGO_PKG_NAME");
    type Props = QueueProps;
    type Secrets = ();
    type Attrs = QueueAttrs;
    type Provider = Aws;

    fn declaration(&self) -> &Declaration {
        &self.declaration
    }

    fn declaration_mut(&mut self) -> &mut Declaration {
        &mut self.declaration
    }

    fn secrets(_: Data) -> Result<()> {
        Ok(())
    }

    fn immutable_props() -> &'static [&'static str] {
        &["name"]
    }
}

spelter::__listed!(Queue<()>);

/// The capability to send messages to the queue `Q`, and to no other:
/// `sqs:SendMessage` on it.
pub struct Send<Q> {
    client: aws_sdk_sqs::Client,
    url: String,
    queue: PhantomData<fn() -> Q>,
}

impl<Q, T> Bindings<Function> for Send<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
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
            queue: PhantomData,
        })
    }
}

#[cfg(not(spelter_function))]
impl<Q, T> crate::DeploymentClient for Send<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Target = Queue<T>;
    fn wiring(attrs: QueueAttrs) -> String {
        attrs.url
    }
}

impl<Q, T> Send<Q>
where
    Q: Declare<Resource = Queue<T>>,
    T: Serialize,
{
    /// Send one message, and return the ID SQS gave it.
    pub async fn send(&self, message: &T) -> Result<String> {
        let sent = self
            .client
            .send_message()
            .queue_url(&self.url)
            .message_body(serde_json::to_string(message)?)
            .send()
            .await
            .map_err(|error| crate::aws::describe(&error))?;
        sent.message_id()
            .map(str::to_owned)
            .ok_or_else(|| spelter::Error::msg("SQS omitted the message id"))
    }
}

/// What Lambda's poller needs on the queue a function consumes. It is not
/// a client: the function is handed the messages.
struct Consume<Q>(PhantomData<fn() -> Q>);

impl<Q, T> Bindings<Function> for Consume<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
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

#[spelter::attrs]
pub struct SubscriptionAttrs {
    #[serde(default)]
    pub queue_arn: String,
    #[serde(default)]
    pub function_arn: String,
    pub uuid: String,
    pub batch_size: u32,
    /// Seconds Lambda gathers messages for. Left out at Lambda's default,
    /// 0, so mappings recorded before it was reported still match.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub batch_window: u32,
    /// The most invocations the queue may run at once, if limited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
    pub partial_failures: bool,
    /// Whether Lambda polls the queue. Off only for a stage whose messages
    /// `dev` delivers itself. Mappings recorded before it was reported were
    /// on.
    #[serde(default = "on")]
    pub enabled: bool,
}

fn is_zero(seconds: &u32) -> bool {
    *seconds == 0
}

fn on() -> bool {
    true
}

/// The event source mapping that delivers a queue's messages to a
/// function. A function whose handler takes a [`Batch`] declares its own,
/// and its methods set what is optional here.
#[spelter::resource("AWS.Lambda.EventSourceMapping", attrs=SubscriptionAttrs, provider=Aws)]
pub struct Subscription {
    #[prop(required, immutable)]
    pub queue_arn: String,
    #[prop(required, immutable)]
    pub function_arn: String,
    /// The most messages one invocation is handed, from 1 through 10,000.
    /// Lambda's default is 10.
    pub batch_size: Option<u32>,
    /// Seconds to gather messages before invoking, from 0 through 300.
    pub batch_window: Option<u32>,
    /// The most invocations the queue may run at once, from 2 through
    /// 1,000.
    pub max_concurrency: Option<u32>,
    /// The function's timeout in seconds, checked against the queue's.
    pub function_timeout: Option<u32>,
    /// The queue's visibility timeout in seconds.
    pub visibility_timeout: Option<u32>,
}

/// One SQS record as Lambda delivers it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    pub(crate) message_id: String,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) attributes: BTreeMap<String, String>,
}

/// The event Lambda sends a consumer.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Records {
    #[serde(rename = "Records")]
    pub(crate) records: Vec<Record>,
}

/// A batch of messages from the queue `Q`, as Lambda delivers them.
///
/// A function whose handler takes one consumes `Q`: adding it declares the
/// event source mapping, with partial batch responses, and lets its role
/// poll and delete from `Q`. Answer with what [`Batch::process`] returns.
pub struct Batch<Q> {
    records: Vec<Record>,
    queue: PhantomData<fn() -> Q>,
}

/// One message of a [`Batch`], its body decoded.
#[derive(Clone, Debug)]
pub struct Message<T> {
    /// The ID SQS gave the message.
    pub id: String,
    /// The message.
    pub body: T,
    /// Its system attributes, such as `ApproximateReceiveCount`.
    pub attributes: BTreeMap<String, String>,
}

impl<T> Message<T> {
    /// How many times SQS has handed out this message, this time included.
    pub fn receive_count(&self) -> u32 {
        self.attributes
            .get("ApproximateReceiveCount")
            .and_then(|count| count.parse().ok())
            .unwrap_or(1)
    }
}

impl<Q> Batch<Q> {
    /// The number of messages.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// True when there are no messages.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The batch for an event as Lambda sends it, to call a consumer in a
    /// test: `{"Records": [{"messageId": "a", "body": "{...}"}]}`.
    pub fn from_event(event: serde_json::Value) -> Result<Self> {
        let Records { records } = serde_json::from_value(event)
            .map_err(|error| spelter::Error::invalid(format!("not an SQS event: {error}")))?;
        Ok(Self::from(Records { records }))
    }
}

impl<Q> From<Records> for Batch<Q> {
    fn from(Records { records }: Records) -> Self {
        Batch {
            records,
            queue: PhantomData,
        }
    }
}

impl<Q, T> Batch<Q>
where
    Q: Declare<Resource = Queue<T>>,
    T: DeserializeOwned,
{
    /// Decode each message and hand it to `process`, one at a time.
    ///
    /// The answer names the messages to retry: those whose body is not a
    /// `T`, and those `process` failed. Lambda deletes the others.
    pub async fn process<F, Fut, E>(self, mut process: F) -> BatchResponse
    where
        F: FnMut(Message<T>) -> Fut,
        Fut: Future<Output = std::result::Result<(), E>>,
    {
        let mut batch_item_failures = vec![];
        for record in self.records {
            let item_identifier = record.message_id.clone();
            let body = match serde_json::from_str(&record.body) {
                Ok(body) => body,
                Err(error) => {
                    eprintln!(
                        "SQS message {item_identifier} is not a {}: {error}",
                        std::any::type_name::<T>()
                    );
                    batch_item_failures.push(Failure { item_identifier });
                    continue;
                }
            };
            let message = Message {
                id: record.message_id,
                body,
                attributes: record.attributes,
            };
            if process(message).await.is_err() {
                batch_item_failures.push(Failure { item_identifier });
            }
        }
        BatchResponse {
            batch_item_failures,
        }
    }
}

/// How a queue's messages reach its consumer. Set it with the methods of
/// a [`Function`] whose handler takes a [`Batch`].
#[derive(Default)]
pub struct Delivery {
    former: Vec<String>,
    batch_size: Option<Input<u32>>,
    batch_window: Option<Input<u32>>,
    max_concurrency: Option<Input<u32>>,
}

impl<B, Q, T> Function<B, Batch<Q>>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    /// Claim the state of this consumer's subscription, its event source
    /// mapping, under an ID it had before. Relative to the function's
    /// scope; a leading slash starts at the root of the stack.
    ///
    /// The subscription's ID is the function's ID followed by
    /// `Subscription`. A consumer deployed when the program named the
    /// subscription itself, as in `.subscribe(&cx, "Delivery")`, says that
    /// name here, and its mapping is renamed instead of created again.
    /// Renaming the function renames the subscription without this. Call
    /// it repeatedly with the most recent ID first.
    pub fn subscription_renamed_from(mut self, previous: impl Into<String>) -> Self {
        self.options_mut().former.push(previous.into());
        self
    }

    /// The most messages one invocation is handed, from 1 through 10,000.
    /// Lambda's default is 10. Above 10, Lambda also needs a
    /// [`batch_window`](Self::batch_window) of at least a second.
    pub fn batch_size(mut self, messages: impl Into<Input<u32>>) -> Self {
        self.options_mut().batch_size = Some(messages.into());
        self
    }

    /// How long Lambda gathers messages before it invokes the function, in
    /// seconds, from 0 through 300. Lambda's default is 0. AWS recommends
    /// adding it to the queue's visibility timeout.
    pub fn batch_window(mut self, seconds: impl Into<Input<u32>>) -> Self {
        self.options_mut().batch_window = Some(seconds.into());
        self
    }

    /// The most invocations this queue may run at once, from 2 through
    /// 1,000. Without it, Lambda scales up to its own limit.
    pub fn max_concurrency(mut self, invocations: impl Into<Input<u32>>) -> Self {
        self.options_mut().max_concurrency = Some(invocations.into());
        self
    }
}

/// A consumer of `Q` may poll and delete from it, and has an event source
/// mapping that always reports partial batch failures.
///
/// The mapping is given the function's timeout and the queue's visibility
/// timeout, so that planning refuses a consumer that may run longer than
/// the queue hides a message it hands out, whichever of the two changed.
impl<Q, T> Trigger for Batch<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Out = BatchResponse;
    type Options = Delivery;

    fn grant(cx: &Scope) -> Result<Given> {
        Given::of::<Function, Consume<Q>>(cx)
    }

    fn companions<B>(cx: &Scope, function: &Handle<Function<B, Self>>, delivery: &Delivery)
    where
        B: Bindings<Function> + core::marker::Send + Sync,
    {
        let queue = cx.resolve::<Q>();
        let id = function.id().rsplit('/').next().unwrap_or_default();
        let mut subscription =
            Subscription::new(format!("{id}Subscription"), &queue.arn, &function.arn)
                .function_timeout(&function.timeout)
                .visibility_timeout(&queue.visibility_timeout);
        if let Some(messages) = &delivery.batch_size {
            subscription = subscription.batch_size(messages.clone());
        }
        if let Some(seconds) = &delivery.batch_window {
            subscription = subscription.batch_window(seconds.clone());
        }
        if let Some(invocations) = &delivery.max_concurrency {
            subscription = subscription.max_concurrency(invocations.clone());
        }
        for previous in &delivery.former {
            subscription = subscription.renamed_from(previous.clone());
        }
        cx.add(subscription);
    }

    fn serve<B: core::marker::Send + Sync + 'static>(
        given: B,
        respond: Respond<B, Self, BatchResponse>,
    ) -> LocalBoxFuture<'static, Result<()>> {
        lambda::serve_events(given, <Batch<Q> as From<Records>>::from, respond)
    }
}

impl<Q, T> Answer<Batch<Q>> for BatchResponse
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    async fn answer(self) -> std::result::Result<BatchResponse, Diagnostic> {
        Ok(self)
    }
}

/// An error fails the whole batch, and Lambda retries every message.
impl<Q, T, Err> Answer<Batch<Q>> for std::result::Result<BatchResponse, Err>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
    Err: Into<Diagnostic> + core::marker::Send,
{
    async fn answer(self) -> std::result::Result<BatchResponse, Diagnostic> {
        self.map_err(lambda::diagnose)
    }
}

/// What a consumer answers: the messages to retry.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchResponse {
    pub batch_item_failures: Vec<Failure>,
}

/// One message to retry.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    pub item_identifier: String,
}
