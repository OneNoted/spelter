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
//! async fn consume(_deps: &(), batch: sqs::Batch<Jobs>) -> Result<()> {
//!     batch
//!         .process(|message| async move {
//!             println!("{}", message.body.body);
//!             Ok(())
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
use std::sync::{Arc, Mutex};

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
///
/// With the `testing` feature, [`Send::memory`] gives one that keeps what
/// is sent, for a native test to read back with [`Send::sent`].
pub struct Send<Q> {
    sink: Sink,
    queue: PhantomData<fn() -> Q>,
}

enum Sink {
    Live {
        client: aws_sdk_sqs::Client,
        url: String,
    },
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Arc<Mutex<Vec<serde_json::Value>>>),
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
            sink: Sink::Live {
                client: aws_sdk_sqs::Client::new(env.config()),
                url,
            },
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
    /// A queue that keeps what is sent to it in memory, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory() -> Self {
        Send {
            sink: Sink::Memory(Default::default()),
            queue: PhantomData,
        }
    }

    /// Send one message, and return the ID SQS gave it. A queue in memory
    /// gives an ID of the same shape, and refuses what SQS refuses: a
    /// message over 1 MiB as JSON, or one with a character SQS does not
    /// carry, such as U+FFFE.
    pub async fn send(&self, message: &T) -> Result<String> {
        match &self.sink {
            Sink::Live { client, url } => {
                let sent = client
                    .send_message()
                    .queue_url(url)
                    .message_body(serde_json::to_string(message)?)
                    .send()
                    .await
                    .map_err(|error| crate::aws::describe(&error))?;
                sent.message_id()
                    .map(str::to_owned)
                    .ok_or_else(|| spelter::Error::msg("SQS omitted the message id"))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Sink::Memory(sent) => {
                accepted(&serde_json::to_string(message)?)?;
                let mut sent = sent.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                sent.push(serde_json::to_value(message)?);
                // SQS gives a UUID; this one counts the messages sent.
                Ok(format!("00000000-0000-4000-8000-{:012x}", sent.len()))
            }
        }
    }

    /// What was sent to a queue in memory, in order. Always empty for a
    /// real queue.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn sent(&self) -> Vec<T>
    where
        T: DeserializeOwned,
    {
        match &self.sink {
            Sink::Live { .. } => Vec::new(),
            Sink::Memory(sent) => sent
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .filter_map(|message| serde_json::from_value(message.clone()).ok())
                .collect(),
        }
    }
}

/// Refuse a message body SQS refuses, with its error code. From
/// <https://docs.aws.amazon.com/AWSSimpleQueueService/latest/APIReference/API_SendMessage.html>:
/// at most 1,048,576 bytes, and only the characters `#x9 | #xA | #xD |
/// #x20` to `#xD7FF` | `#xE000` to `#xFFFD` | `#x10000` to `#x10FFFF`.
#[cfg(all(feature = "testing", not(spelter_function)))]
fn accepted(body: &str) -> Result<()> {
    const LARGEST: usize = 1_048_576;
    if body.len() > LARGEST {
        return Err(spelter::Error::msg(format!(
            "InvalidParameterValue: One or more parameters are invalid. Reason: Message must be shorter than {LARGEST} bytes."
        )));
    }
    let carried = |c: char| matches!(c, '\u{9}' | '\u{A}' | '\u{D}' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..);
    if let Some(c) = body.chars().find(|&c| !carried(c)) {
        return Err(spelter::Error::msg(format!(
            "InvalidMessageContents: Invalid binary character '#x{:X}' was found in the message body",
            u32::from(c)
        )));
    }
    Ok(())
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
    /// The function, by its alias ARN. Lambda changes it in place.
    #[prop(required)]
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
/// poll and delete from `Q`. The handler returns `spelter::Result<()>`.
/// When it returns `Ok`, Lambda deletes every message except those it
/// retried; when it fails, every message it did not acknowledge is
/// delivered again. Acknowledge or retry one message with [`Message::ack`]
/// and [`Message::retry`]; the first of the two wins. [`Batch::process`]
/// does this for each message.
///
/// A Worker's `queues::Batch` reads the same way.
pub struct Batch<Q> {
    records: Arc<Vec<Record>>,
    marks: Marks,
    queue: PhantomData<fn() -> Q>,
}

/// What the handler said of each message, by ID: the first call wins.
#[derive(Clone, Default)]
struct Marks(Arc<Mutex<Vec<(String, bool)>>>);

impl Marks {
    fn mark(&self, id: &str, retry: bool) {
        let mut marks = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !marks.iter().any(|(marked, _)| marked == id) {
            marks.push((id.to_owned(), retry));
        }
    }

    /// The IDs marked `retry`, or with `unmarked`, also those not marked.
    fn retried(&self, records: &[Record], unmarked: bool) -> Vec<String> {
        let marks = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        records
            .iter()
            .filter(
                |record| match marks.iter().find(|(id, _)| *id == record.message_id) {
                    Some((_, retry)) => *retry,
                    None => unmarked,
                },
            )
            .map(|record| record.message_id.clone())
            .collect()
    }

    fn any_acknowledged(&self) -> bool {
        let marks = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        marks.iter().any(|(_, retry)| !retry)
    }
}

/// One message of a [`Batch`], its body decoded.
pub struct Message<'a, T> {
    /// The ID SQS gave the message.
    pub id: String,
    /// How many times SQS has handed out the message, this time included.
    pub attempts: u32,
    /// The message.
    pub body: T,
    marks: &'a Marks,
}

impl<T> Message<'_, T> {
    /// Acknowledge the message, so that it is not delivered again even if
    /// the handler later fails. Ignored if the message was retried first.
    pub fn ack(&self) {
        self.marks.mark(&self.id, false);
    }

    /// Deliver the message again later, even if the handler succeeds.
    /// Ignored if the message was acknowledged first.
    pub fn retry(&self) {
        self.marks.mark(&self.id, true);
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

    /// The IDs of the messages the handler retried, in the order of the
    /// batch. A clone sees what the handler said of each message.
    pub fn retried(&self) -> Vec<String> {
        self.marks.retried(&self.records, false)
    }
}

impl<Q> Clone for Batch<Q> {
    fn clone(&self) -> Self {
        Batch {
            records: self.records.clone(),
            marks: self.marks.clone(),
            queue: PhantomData,
        }
    }
}

impl<Q> From<Records> for Batch<Q> {
    fn from(Records { records }: Records) -> Self {
        Batch {
            records: Arc::new(records),
            marks: Marks::default(),
            queue: PhantomData,
        }
    }
}

impl<Q, T> Batch<Q>
where
    Q: Declare<Resource = Queue<T>>,
{
    /// A batch of these messages, to call a consumer in a test. The IDs
    /// are their positions.
    pub fn new(messages: impl IntoIterator<Item = T>) -> Self
    where
        T: Serialize,
    {
        let records = messages
            .into_iter()
            .enumerate()
            .map(|(index, body)| Record {
                message_id: index.to_string(),
                body: serde_json::to_string(&body).unwrap_or_default(),
                attributes: BTreeMap::new(),
            })
            .collect();
        Self::from(Records { records })
    }

    /// Each message, its body decoded as `T`. A body that is not a `T` is
    /// an error for that message alone.
    pub fn messages(&self) -> impl Iterator<Item = Result<Message<'_, T>>>
    where
        T: DeserializeOwned,
    {
        self.records.iter().map(|record| {
            let body = serde_json::from_str(&record.body).map_err(|error| {
                spelter::Error::invalid(format!(
                    "SQS message {} is not a {}: {error}",
                    record.message_id,
                    std::any::type_name::<T>()
                ))
            })?;
            Ok(Message {
                id: record.message_id.clone(),
                attempts: record
                    .attributes
                    .get("ApproximateReceiveCount")
                    .and_then(|count| count.parse().ok())
                    .unwrap_or(1),
                body,
                marks: &self.marks,
            })
        })
    }

    /// Hand each message to `process`, one at a time, and acknowledge it
    /// when `process` succeeds. A message whose body is not a `T`, or that
    /// `process` fails, is logged and retried on its own; the others are
    /// not delivered again.
    ///
    /// ```no_run
    /// # use spelter::prelude::*;
    /// # use spelter_aws::sqs;
    /// # #[derive(serde::Serialize, serde::Deserialize)]
    /// # pub struct Job { body: String }
    /// # declare! { pub Jobs: sqs::Queue<Job> = sqs::Queue::new("Jobs"); }
    /// async fn consume(_deps: &(), batch: sqs::Batch<Jobs>) -> Result<()> {
    ///     batch
    ///         .process(|message| async move {
    ///             println!("{}", message.body.body);
    ///             Ok(())
    ///         })
    ///         .await
    /// }
    /// ```
    pub async fn process<F, Fut>(&self, mut process: F) -> Result<()>
    where
        T: DeserializeOwned,
        F: FnMut(Message<'_, T>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        for (record, message) in self.records.iter().zip(self.messages()) {
            let message = match message {
                Ok(message) => message,
                Err(error) => {
                    eprintln!("{error}; it is retried");
                    self.marks.mark(&record.message_id, true);
                    continue;
                }
            };
            let id = message.id.clone();
            match process(message).await {
                Ok(()) => self.marks.mark(&id, false),
                Err(error) => {
                    eprintln!("SQS message {id} failed: {error}; it is retried");
                    self.marks.mark(&id, true);
                }
            }
        }
        Ok(())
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
        let former = self.options_mut().former.clone();
        self.declaration
            .set::<Vec<String>>("former_subscriptions", former);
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
    type Out = ();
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

    /// Answer each batch with the messages to retry, from what the handler
    /// said of each. When the handler fails, the messages it did not
    /// acknowledge are retried; if it acknowledged none, the invocation
    /// fails, and Lambda retries the whole batch and counts the error.
    fn serve<B: core::marker::Send + Sync + 'static>(
        given: B,
        respond: Respond<B, Self, ()>,
    ) -> LocalBoxFuture<'static, Result<()>> {
        let answered: Respond<B, Self, BatchResponse> =
            Arc::new(move |given: &B, batch: Batch<Q>| {
                let respond = respond.clone();
                Box::pin(async move {
                    let (records, marks) = (batch.records.clone(), batch.marks.clone());
                    outcome(&records, &marks, respond(given, batch).await)
                })
            });
        lambda::serve_events(given, <Batch<Q> as From<Records>>::from, answered)
    }
}

/// What Lambda is told of a batch, from what the handler said of each
/// message and how it ended.
fn outcome(
    records: &[Record],
    marks: &Marks,
    answer: std::result::Result<(), Diagnostic>,
) -> std::result::Result<BatchResponse, Diagnostic> {
    let failed = match answer {
        Ok(()) => false,
        Err(diagnostic) if !marks.any_acknowledged() => return Err(diagnostic),
        Err(diagnostic) => {
            eprintln!(
                "the handler failed: {}; the messages it did not acknowledge are retried",
                diagnostic.error_message
            );
            true
        }
    };
    Ok(BatchResponse {
        batch_item_failures: marks
            .retried(records, failed)
            .into_iter()
            .map(|item_identifier| Failure { item_identifier })
            .collect(),
    })
}

impl<Q, T> Answer<Batch<Q>> for Result<()>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    async fn answer(self) -> std::result::Result<(), Diagnostic> {
        self.map_err(lambda::diagnose)
    }
}

/// What a consumer answers Lambda: the messages to retry. See
/// <https://docs.aws.amazon.com/lambda/latest/dg/services-sqs-errorhandling.html#services-sqs-batchfailurereporting>.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BatchResponse {
    pub(crate) batch_item_failures: Vec<Failure>,
}

/// One message to retry.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Failure {
    pub(crate) item_identifier: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn records(ids: &[&str]) -> Vec<Record> {
        ids.iter()
            .map(|id| Record {
                message_id: (*id).to_owned(),
                body: "{}".into(),
                attributes: BTreeMap::new(),
            })
            .collect()
    }

    fn failed() -> std::result::Result<(), Diagnostic> {
        Err(lambda::diagnose(spelter::Error::msg("the archive is down")))
    }

    /// Lambda deletes what the answer does not name: a success names the
    /// retried messages, a failure every message not acknowledged, and a
    /// failure that acknowledged nothing fails the whole invocation.
    #[test]
    fn a_batch_is_answered_by_what_the_handler_said_of_each_message() {
        let records = records(&["a", "b", "c", "d"]);
        let marks = Marks::default();
        marks.mark("a", false);
        marks.mark("b", true);
        // The first call wins, as on Cloudflare.
        marks.mark("b", false);
        marks.mark("a", true);
        let answer =
            |result| serde_json::to_value(outcome(&records, &marks, result).unwrap()).unwrap();
        assert_eq!(
            answer(Ok(())),
            json!({"batchItemFailures": [{"itemIdentifier": "b"}]})
        );
        assert_eq!(
            answer(failed()),
            json!({"batchItemFailures": [
                {"itemIdentifier": "b"}, {"itemIdentifier": "c"}, {"itemIdentifier": "d"}
            ]})
        );
        let error = outcome(&records, &Marks::default(), failed()).unwrap_err();
        assert_eq!(error.error_type, lambda::HANDLER_ERROR);
        assert_eq!(error.error_message, "the archive is down");
    }
}
