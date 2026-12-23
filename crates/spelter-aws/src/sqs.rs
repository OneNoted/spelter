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

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use spelter::futures::future::LocalBoxFuture;
use spelter::{Data, Declaration, Given, Grant, prelude::*};

use crate::Aws;
use crate::iam::{Needs, Reaches, Statement};
use crate::lambda::{self, Answer, Diagnostic, Function, Respond, Trigger};
#[cfg(feature = "cloudflare")]
use spelter_cloudflare::worker::Worker;

#[cfg(not(spelter_function))]
mod deploy;
#[cfg(not(target_arch = "wasm32"))]
mod live;
#[cfg(feature = "cloudflare")]
mod signed;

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

#[derive(Clone, Debug, Deserialize)]
pub struct QueueProps {
    /// Omit for a unique name per generation.
    #[serde(default)]
    pub name: Option<String>,
    /// Seconds before an unacknowledged message is visible again.
    #[serde(default)]
    pub visibility_timeout: Option<u32>,
}

impl<T> Queue<T> {
    /// Declare an `AWS.SQS.Queue` with this ID.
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

    /// Seconds before an unacknowledged message is visible again. Give a
    /// consumer at least its timeout.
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

/// `sqs:SendMessage` on the queue `Q` and no other.
///
/// With the `testing` feature, [`Send::memory`] keeps what is sent for
/// [`Send::sent`] to read back.
pub struct Send<Q> {
    sink: Sink,
    queue: PhantomData<fn() -> Q>,
}

enum Sink {
    #[cfg(not(target_arch = "wasm32"))]
    Live {
        client: aws_sdk_sqs::Client,
        url: String,
    },
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Arc<Mutex<Vec<serde_json::Value>>>),
    #[cfg(feature = "cloudflare")]
    Signed {
        client: crate::worker::Client,
        url: String,
    },
}

fn send<H, Q, T>(cx: &Scope) -> Result<Grant<H, String>>
where
    H: Reaches,
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    let queue = cx.resolve::<Q>();
    let capability = "AWS.SQS.SendMessage";
    let needs = [Needs::new(["sqs:SendMessage"], [&queue.arn])];
    let grant = H::wired::<Q>(capability, "QUEUE", &queue.url).may("send to", &queue);
    H::reach::<Q, _>(cx, capability, &needs, grant)
}

impl<Q, T> Bindings<Function> for Send<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
        send::<_, Q, T>(cx)
    }

    #[cfg(target_arch = "wasm32")]
    async fn connect(_: String, _: &lambda::Env) -> Result<Self> {
        Err(lambda::elsewhere())
    }

    #[cfg(not(target_arch = "wasm32"))]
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

#[cfg(feature = "cloudflare")]
impl<Q, T> Bindings<Worker> for Send<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Worker, String>> {
        send::<_, Q, T>(cx)
    }

    async fn connect(wired: String, env: &spelter_cloudflare::worker::Env) -> Result<Self> {
        let (client, url) = crate::worker::Client::connect(env, &wired)?;
        Ok(Self {
            sink: Sink::Signed { client, url },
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
    /// Keeps what is sent in memory, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory() -> Self {
        Send {
            sink: Sink::Memory(Default::default()),
            queue: PhantomData,
        }
    }

    /// Returns the ID SQS gave the message. A queue in memory refuses what SQS
    /// refuses: over 1 MiB as JSON, or a character SQS does not carry, such as
    /// U+FFFE.
    pub async fn send(&self, message: &T) -> Result<String> {
        match self.sink {
            #[cfg(not(target_arch = "wasm32"))]
            Sink::Live {
                ref client,
                ref url,
            } => live::send(client, url, &serde_json::to_string(message)?).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Sink::Memory(ref sent) => {
                accepted(&serde_json::to_string(message)?)?;
                let mut sent = sent.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                sent.push(serde_json::to_value(message)?);
                Ok(format!("00000000-0000-4000-8000-{:012x}", sent.len()))
            }
            #[cfg(feature = "cloudflare")]
            Sink::Signed {
                ref client,
                ref url,
            } => signed::send(client, url, &serde_json::to_string(message)?).await,
        }
    }

    /// In order. Always empty for a real queue.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn sent(&self) -> Vec<T>
    where
        T: DeserializeOwned,
    {
        match &self.sink {
            Sink::Live { .. } => Vec::new(),
            #[cfg(feature = "cloudflare")]
            Sink::Signed { .. } => Vec::new(),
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

struct Consume<Q>(PhantomData<fn() -> Q>);

impl<Q, T> Bindings<Function> for Consume<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
        let queue = cx.resolve::<Q>();
        Ok(Grant::new(crate::lambda::QUEUE_EVENT_SOURCE, &queue.arn)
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
    /// Seconds Lambda gathers messages for. Lambda's default is 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub batch_window: u32,
    /// If limited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
    pub partial_failures: bool,
    /// Off only for a stage whose messages `dev` delivers itself.
    #[serde(default = "on")]
    pub enabled: bool,
}

fn is_zero(seconds: &u32) -> bool {
    *seconds == 0
}

fn on() -> bool {
    true
}

/// The event source mapping that delivers a queue's messages to a function. A
/// function whose handler takes a [`Batch`] declares its own.
#[spelter::resource("AWS.Lambda.EventSourceMapping", attrs=SubscriptionAttrs, provider=Aws)]
pub struct Subscription {
    #[prop(required, immutable)]
    pub queue_arn: String,
    /// By its alias ARN. Lambda changes it in place.
    #[prop(required)]
    pub function_arn: String,
    /// From 1 through 10,000. Lambda's default is 10.
    pub batch_size: Option<u32>,
    /// Seconds to gather messages before invoking, from 0 through 300.
    pub batch_window: Option<u32>,
    /// From 2 through 1,000.
    pub max_concurrency: Option<u32>,
    /// In seconds, checked against the queue's.
    pub function_timeout: Option<u32>,
    /// In seconds.
    pub visibility_timeout: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    pub(crate) message_id: String,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) attributes: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Records {
    #[serde(rename = "Records")]
    pub(crate) records: Vec<Record>,
}

/// A batch of messages from the queue `Q`, as Lambda delivers them.
///
/// A handler that takes one consumes `Q`: the event source mapping is declared
/// with partial batch responses, and the role may poll and delete from `Q`.
/// When the handler returns `Ok`, Lambda deletes every message it did not
/// retry. When it fails, every message not acknowledged comes again.
/// [`Message::ack`] or [`Message::retry`] decides one message, and the first
/// call wins. [`Batch::process`] does this for each.
pub struct Batch<Q> {
    records: Arc<Vec<Record>>,
    marks: Marks,
    queue: PhantomData<fn() -> Q>,
}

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
    pub id: String,
    /// How many times SQS has handed it out, this time included.
    pub attempts: u32,
    pub body: T,
    marks: &'a Marks,
}

impl<T> Message<'_, T> {
    /// It is not delivered again even if the handler fails. Ignored after
    /// [`Message::retry`].
    pub fn ack(&self) {
        self.marks.mark(&self.id, false);
    }

    /// Deliver it again later even if the handler succeeds. Ignored after
    /// [`Message::ack`].
    pub fn retry(&self) {
        self.marks.mark(&self.id, true);
    }
}

impl<Q> Batch<Q> {
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// From an event as Lambda sends it, to call a consumer in a test:
    /// `{"Records": [{"messageId": "a", "body": "{...}"}]}`.
    pub fn from_event(event: serde_json::Value) -> Result<Self> {
        let Records { records } = serde_json::from_value(event)
            .map_err(|error| spelter::Error::invalid(format!("not an SQS event: {error}")))?;
        Ok(Self::from(Records { records }))
    }

    /// IDs of the messages the handler retried, in batch order. A clone sees
    /// the same.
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
    /// For calling a consumer in a test. The IDs are their positions.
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

    /// A body that is not a `T` is an error for that message alone.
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

/// How a queue's messages reach its consumer. Set it with the methods of a
/// [`Function`] whose handler takes a [`Batch`].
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
    /// Claim the state of this consumer's event source mapping under an earlier
    /// ID, relative to the function's scope, or from the stack root after a
    /// leading slash.
    ///
    /// The subscription's ID is the function's followed by `Subscription`. A
    /// consumer deployed when the program named it, as in `.subscribe(&cx,
    /// "Delivery")`, gives that name here so the mapping is renamed instead of
    /// recreated. Renaming the function renames it without this. Call
    /// repeatedly, most recent first.
    pub fn subscription_renamed_from(mut self, previous: impl Into<String>) -> Self {
        self.options_mut().former.push(previous.into());
        self
    }

    /// From 1 through 10,000. Lambda's default is 10. Above 10, Lambda also
    /// needs a [`batch_window`](Self::batch_window) of at least a second.
    pub fn batch_size(mut self, messages: impl Into<Input<u32>>) -> Self {
        self.options_mut().batch_size = Some(messages.into());
        self
    }

    /// Seconds Lambda gathers messages before invoking, from 0 through 300.
    /// Lambda's default is 0. AWS recommends adding it to the queue's
    /// visibility timeout.
    pub fn batch_window(mut self, seconds: impl Into<Input<u32>>) -> Self {
        self.options_mut().batch_window = Some(seconds.into());
        self
    }

    /// From 2 through 1,000. Without it, Lambda scales to its own limit.
    pub fn max_concurrency(mut self, invocations: impl Into<Input<u32>>) -> Self {
        self.options_mut().max_concurrency = Some(invocations.into());
        self
    }
}

/// A consumer may poll and delete from `Q`, and its event source mapping always
/// reports partial batch failures. Planning refuses a consumer whose timeout
/// exceeds the queue's visibility timeout, whichever of the two changed.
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

    #[test]
    fn a_batch_is_answered_by_what_the_handler_said_of_each_message() {
        let records = records(&["a", "b", "c", "d"]);
        let marks = Marks::default();
        marks.mark("a", false);
        marks.mark("b", true);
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
