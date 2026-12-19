//! Cloudflare Queues: a queue that carries one message type, the
//! capability to send to it, and a Worker that consumes it.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{queues, worker::{Request, Response, Worker}};
//!
//! #[derive(serde::Serialize, serde::Deserialize)]
//! pub struct Change {
//!     pub key: String,
//! }
//!
//! declare! {
//!     pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
//!     pub Api: Worker<ApiDeps> = Worker::new("Api").handler(fetch).handler(consume);
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     changes: queues::Send<Changes>,
//! }
//!
//! async fn fetch(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     deps.changes.send(&Change { key: request.path().into() }).await?;
//!     Ok(Response::ok("queued"))
//! }
//!
//! async fn consume(_deps: &ApiDeps, batch: queues::Batch<Changes>) -> Result<()> {
//!     batch
//!         .process(|message| async move {
//!             spelter_cloudflare::log!("{} changed", message.body.key);
//!             Ok(())
//!         })
//!         .await
//! }
//! ```
//!
//! A Worker whose handler takes a [`Batch<Q>`] is `Q`'s consumer: adding
//! it declares the [`Consumer`] beside it, and the plan says it may
//! consume `Q`. A Worker can [consume several queues](https://developers.cloudflare.com/workers/wrangler/configuration/#queues), one handler each,
//! and a queue has [one consumer](https://developers.cloudflare.com/queues/reference/how-queues-works/#create-a-consumer-worker). How a queue's messages are delivered is
//! set right after its handler:
//!
//! ```no_run
//! # use spelter::prelude::*;
//! # use spelter_cloudflare::{queues, worker::Worker};
//! # #[derive(serde::Serialize, serde::Deserialize)]
//! # pub struct Change { key: String }
//! # async fn consume(_deps: &(), _: queues::Batch<Changes>) -> Result<()> { Ok(()) }
//! declare! {
//!     pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
//!     pub Failed: queues::Queue<Change> = queues::Queue::new("Failed");
//!     pub Audit: Worker<()> = Worker::new("Audit")
//!         .handler(consume)
//!         .batch_size(50)
//!         .max_retries(5)
//!         .dead_letter_queue::<Failed>();
//! }
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Data, Declaration, Given, Grant, Input};

use crate::binding::{Allow, binding_name_of, declared_name};
use crate::worker::{self, Answer, Draft, Env, Trigger, Worker, slot};

/// What a deployed queue reports.
#[spelter::attrs]
pub struct QueueAttrs {
    pub name: String,
    /// Its ID on Cloudflare. `None` in local Wrangler, where a queue is
    /// known by name.
    #[serde(default)]
    pub id: Option<String>,
    /// The account it is in. `None` in local Wrangler.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Seconds every message waits before delivery.
    #[serde(default)]
    pub delivery_delay: Option<u32>,
    /// Seconds an unconsumed message is kept.
    #[serde(default)]
    pub message_retention_period: Option<u32>,
}

/// A Cloudflare queue whose messages are `T`, as JSON.
///
/// The provider creates it, named from the stack, stage and ID unless
/// [`Queue::name`] says otherwise.
pub struct Queue<T> {
    declaration: Declaration,
    message: PhantomData<fn() -> T>,
}

/// The props of a [`Queue`] as its provider reads them.
#[derive(Clone, Debug, serde::Deserialize, Serialize)]
pub struct QueueProps {
    /// Omit for a name generated from the stack, stage and ID.
    #[serde(default)]
    pub name: Option<String>,
    /// Seconds every message waits before delivery. [Cloudflare's default](https://developers.cloudflare.com/queues/configuration/configure-queues/#queue-configuration)
    /// if omitted.
    #[serde(default)]
    pub delivery_delay: Option<u32>,
    /// Seconds an unconsumed message is kept. [Cloudflare's default](https://developers.cloudflare.com/queues/configuration/configure-queues/#queue-configuration) if
    /// omitted.
    #[serde(default)]
    pub message_retention_period: Option<u32>,
}

impl<T> Queue<T> {
    /// Declare a queue with this ID.
    pub fn new(id: impl Into<String>) -> Self {
        Queue {
            declaration: Declaration::new(id),
            message: PhantomData,
        }
    }

    /// The queue's name. Changing it replaces the queue.
    pub fn name(mut self, name: impl Into<Input<String>>) -> Self {
        self.declaration.set::<String>("name", name);
        self
    }

    /// Seconds every message waits before it is delivered.
    pub fn delivery_delay(mut self, seconds: impl Into<Input<u32>>) -> Self {
        self.declaration.set::<u32>("delivery_delay", seconds);
        self
    }

    /// Seconds an unconsumed message is kept before it is dropped.
    pub fn message_retention_period(mut self, seconds: impl Into<Input<u32>>) -> Self {
        self.declaration
            .set::<u32>("message_retention_period", seconds);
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
    const TYPE: &'static str = "Cloudflare.Queue";
    const ORIGIN: &'static str = env!("CARGO_PKG_NAME");
    type Props = QueueProps;
    type Secrets = ();
    type Attrs = QueueAttrs;
    type Provider = crate::Cloudflare;

    fn declaration(&self) -> &Declaration {
        &self.declaration
    }

    fn declaration_mut(&mut self) -> &mut Declaration {
        &mut self.declaration
    }

    fn secrets(_: Data) -> spelter::Result<()> {
        Ok(())
    }

    fn immutable_props() -> &'static [&'static str] {
        &["name"]
    }
}

spelter::__listed!(Queue<()>);

/// The capability to send messages to the queue `Q`, and to no other.
///
/// A [producer binding](https://developers.cloudflare.com/queues/configuration/javascript-apis/#queue) can send messages and read queue metrics.
/// It cannot read or delete messages. The binding is named after `Q`.
///
/// With the `testing` feature, [`Send::memory`] gives one that keeps what
/// is sent, for a native test to read back with [`Send::sent`].
pub struct Send<Q> {
    sink: Sink,
    target: PhantomData<fn() -> Q>,
}

enum Sink {
    Live(::worker::Queue),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>),
}

impl<Q, T> Bindings<Worker> for Send<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<Q>();
        let queue = cx.resolve::<Q>();
        Ok(Grant::new("Cloudflare.Queue.Send", name.clone())
            .may("send to", &queue)
            .allow(Allow::binding(
                &name,
                "queue",
                [("queue_name", Input::from(&queue.name).erase())],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        Ok(Send {
            sink: Sink::Live(env.queue(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?),
            target: PhantomData,
        })
    }
}

/// What a queue takes, as Cloudflare documents it: a message of at most
/// 128 KB, and a batch of at most 100 messages and 256 KB in all, where
/// "1 KB is measured as 1000 bytes"
/// (<https://developers.cloudflare.com/queues/platform/limits/>). A
/// message is sent as JSON. In memory, reserve 100 bytes per message
/// for internal metadata within the individual message limit.
#[cfg(all(feature = "testing", not(spelter_function)))]
mod limits {
    use serde::Serialize;

    const METADATA: usize = 100;
    const LARGEST_MESSAGE: usize = 128_000 - METADATA;
    const LARGEST_BATCH: usize = 256_000;
    const MOST_MESSAGES: usize = 100;

    fn refused(why: String) -> spelter::Error {
        spelter::Error::msg(format!("Queue send failed: {why} (15000)"))
    }

    fn size(message: &impl Serialize) -> spelter::Result<usize> {
        Ok(serde_json::to_string(message)?.len())
    }

    pub(super) fn message(message: &impl Serialize) -> spelter::Result<()> {
        let size = size(message)?;
        if size > LARGEST_MESSAGE {
            return Err(refused(format!(
                "reduce the {size}-byte JSON message to {LARGEST_MESSAGE} bytes. The in-memory queue reserves {METADATA} of the 128000 bytes for internal metadata"
            )));
        }
        Ok(())
    }

    pub(super) fn batch<T: Serialize>(messages: &[T]) -> spelter::Result<()> {
        if messages.is_empty() {
            return Err(spelter::Error::msg(
                "sendBatch() requires at least one message",
            ));
        }
        if messages.len() > MOST_MESSAGES {
            return Err(refused(format!(
                "the batch holds {} messages, over the {MOST_MESSAGES} a batch takes",
                messages.len()
            )));
        }
        let mut total = 0;
        for message in messages {
            self::message(message)?;
            total += size(message)?;
        }
        if total > LARGEST_BATCH {
            return Err(refused(format!(
                "the batch is {total} bytes as JSON, over the {LARGEST_BATCH} a batch takes"
            )));
        }
        Ok(())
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
            target: PhantomData,
        }
    }

    /// Send one message.
    pub async fn send(&self, message: &T) -> spelter::Result<()> {
        match &self.sink {
            Sink::Live(queue) => queue.send(message).await.map_err(crate::refusal::worker),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Sink::Memory(sent) => {
                limits::message(message)?;
                sent.lock().unwrap().push(serde_json::to_value(message)?);
                Ok(())
            }
        }
    }

    /// Send several messages in one call.
    pub async fn send_batch(&self, messages: impl IntoIterator<Item = T>) -> spelter::Result<()> {
        match &self.sink {
            Sink::Live(queue) => {
                let batch = ::worker::BatchMessageBuilder::new()
                    .messages(messages)
                    .build();
                queue
                    .send_batch(batch)
                    .await
                    .map_err(crate::refusal::worker)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Sink::Memory(sent) => {
                let messages: Vec<T> = messages.into_iter().collect();
                limits::batch(&messages)?;
                for message in messages {
                    sent.lock().unwrap().push(serde_json::to_value(&message)?);
                }
                Ok(())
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
            Sink::Live(_) => Vec::new(),
            Sink::Memory(sent) => sent
                .lock()
                .unwrap()
                .iter()
                .filter_map(|message| serde_json::from_value(message.clone()).ok())
                .collect(),
        }
    }
}

/// What a deployed consumer reports.
#[spelter::attrs]
pub struct ConsumerAttrs {
    /// The name of the queue it consumes.
    pub queue: String,
    /// The Worker script it delivers to.
    pub script: String,
    /// Its ID on Cloudflare. `None` in local Wrangler.
    #[serde(default)]
    pub consumer_id: Option<String>,
    /// The queue's ID on Cloudflare. `None` in local Wrangler.
    #[serde(default)]
    pub queue_id: Option<String>,
    /// The account it is in. `None` in local Wrangler.
    #[serde(default)]
    pub account_id: Option<String>,
}

/// What delivers a queue's messages to a Worker. A Worker with a handler
/// for the queue declares it beside itself, as `ApiChangesConsumer` for
/// the Worker `Api` and the queue `Changes`; it is never declared by hand.
///
/// A queue has [at most one consumer](https://developers.cloudflare.com/queues/reference/how-queues-works/#create-a-consumer-worker). A program in which two Workers
/// consume one queue fails before planning or building. To [update the consumer](https://developers.cloudflare.com/api/queues/consumers/methods/replace/)
/// in place, rename the Worker with `renamed_from` or call
/// `.consumer_renamed_from("Old")` on the new handler.
#[spelter::resource("Cloudflare.Queue.Consumer", attrs = ConsumerAttrs, provider = crate::Cloudflare)]
pub struct Consumer {
    /// The name of the queue. Changing it replaces the consumer.
    #[prop(required, immutable)]
    pub queue: String,
    /// The Worker script the queue delivers to.
    #[prop(required)]
    pub script: String,
    /// The most messages in one batch, [1 through 100](https://developers.cloudflare.com/queues/configuration/batching-retries/#batch-settings).
    pub batch_size: Option<u32>,
    /// The longest a batch waits to fill, in seconds, [0 through 60](https://developers.cloudflare.com/queues/configuration/batching-retries/#batch-settings).
    pub batch_window: Option<u32>,
    /// How often a message is retried, [0 through 100](https://developers.cloudflare.com/queues/platform/limits/).
    pub max_retries: Option<u32>,
    /// How long a retried message waits, in seconds, [0 through 86,400](https://developers.cloudflare.com/queues/configuration/batching-retries/#delay-messages).
    pub retry_delay: Option<u32>,
    /// The most batches handled at once, [1 through 250](https://developers.cloudflare.com/queues/configuration/consumer-concurrency/#set-concurrency-settings-in-the-cloudflare-dashboard).
    pub max_concurrency: Option<u32>,
    /// The name of the [queue](https://developers.cloudflare.com/queues/configuration/batching-retries/#delivery-failure) that receives messages that ran out of
    /// retries.
    pub dead_letter_queue: Option<String>,
}

#[cfg(not(spelter_function))]
pub(crate) fn check_consumer(props: &ConsumerProps) -> spelter::Result<()> {
    Settings {
        batch_size: props.batch_size,
        batch_window: props.batch_window,
        max_retries: props.max_retries,
        retry_delay: props.retry_delay,
        max_concurrency: props.max_concurrency,
        ..Settings::default()
    }
    .check(&props.queue)?;
    if props.dead_letter_queue.as_ref() == Some(&props.queue) {
        return Err(spelter::Error::invalid(format!(
            "the queue {} is its own dead-letter queue; name another queue",
            props.queue
        )));
    }
    Ok(())
}

type DeadLetter = fn(&Scope) -> spelter::Output<String>;

#[derive(Clone, Default)]
pub(crate) struct Settings {
    batch_size: Option<u32>,
    batch_window: Option<u32>,
    max_retries: Option<u32>,
    retry_delay: Option<u32>,
    max_concurrency: Option<u32>,
    dead_letter: Option<DeadLetter>,
    former: Vec<String>,
}

/// [Queue limits](https://developers.cloudflare.com/queues/platform/limits/) and [batch settings](https://developers.cloudflare.com/queues/configuration/batching-retries/#batch-settings) constrain consumer configuration.
const RANGES: [(&str, u32, u32, &str); 5] = [
    ("batch_size", 1, 100, "messages"),
    ("batch_window", 0, 60, "seconds"),
    ("max_retries", 0, 100, "retries"),
    ("retry_delay", 0, 86_400, "seconds"),
    ("max_concurrency", 1, 250, "batches at once"),
];

impl Settings {
    fn values(&self) -> [Option<u32>; 5] {
        [
            self.batch_size,
            self.batch_window,
            self.max_retries,
            self.retry_delay,
            self.max_concurrency,
        ]
    }

    fn check(&self, queue: &str) -> spelter::Result<()> {
        for ((name, low, high, unit), value) in RANGES.iter().zip(self.values()) {
            if let Some(value) = value
                && !(*low..=*high).contains(&value)
            {
                return Err(spelter::Error::invalid(format!(
                    "the consumer of {queue} sets {name} to {value}; Cloudflare takes {low} through {high} {unit}"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Consumption {
    pub(crate) key: String,
    name: &'static str,
    pub(crate) queue_type: &'static str,
    pub(crate) settings: Settings,
    grant: fn(&Scope, &Consumption) -> spelter::Result<Given>,
    declare: fn(&Scope, &str, &str, &spelter::Output<String>, &Consumption),
}

impl Consumption {
    pub(crate) fn grant(&self, cx: &Scope) -> spelter::Result<Given> {
        (self.grant)(cx, self)
    }

    pub(crate) fn declare(
        &self,
        cx: &Scope,
        worker: &str,
        name: &str,
        script: &spelter::Output<String>,
    ) {
        (self.declare)(cx, worker, name, script, self)
    }
}

fn consume_grant<Q, T>(cx: &Scope, consumption: &Consumption) -> spelter::Result<Given>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    consumption.settings.check(consumption.queue_type)?;
    let queue = cx.resolve::<Q>();
    let fields = vec![
        ("type", Input::from("queue_consumer".to_owned()).erase()),
        ("queue_name", Input::from(&queue.name).erase()),
        ("handler", Input::from(consumption.key.clone()).erase()),
    ];
    Given::grant::<Worker, String>(
        cx,
        Grant::new("Cloudflare.Queue.Consume", consumption.key.clone())
            .may("consume", &queue)
            .allow(Input::fields(fields)),
    )
}

fn consumed_twice(first: &str, second: &str, queue: &str) -> String {
    let from = if first.contains('/') {
        format!("/{first}")
    } else {
        first.to_owned()
    };
    format!(
        "the Workers {first} and {second} both have a handler for the queue {queue}, and a queue delivers to one Worker. Keep the handler on one of them; to move the queue from {first} to {second} without a moment in which nothing consumes it, remove {first}'s handler and give {second}'s `.consumer_renamed_from(\"{from}\")`"
    )
}

fn declare_consumer<Q, T>(
    cx: &Scope,
    worker: &str,
    name: &str,
    script: &spelter::Output<String>,
    consumption: &Consumption,
) where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    let queue = cx.resolve::<Q>();
    cx.claim_alone(&queue, worker, consumed_twice);
    let settings = &consumption.settings;
    let suffix = format!("{}Consumer", consumption.name);
    let mut consumer = Consumer::new(format!("{name}{suffix}"), &queue.name, script);
    if let Some(value) = settings.batch_size {
        consumer = consumer.batch_size(value);
    }
    if let Some(value) = settings.batch_window {
        consumer = consumer.batch_window(value);
    }
    if let Some(value) = settings.max_retries {
        consumer = consumer.max_retries(value);
    }
    if let Some(value) = settings.retry_delay {
        consumer = consumer.retry_delay(value);
    }
    if let Some(value) = settings.max_concurrency {
        consumer = consumer.max_concurrency(value);
    }
    if let Some(dead_letter) = settings.dead_letter {
        consumer = consumer.dead_letter_queue(dead_letter(cx));
    }
    for previous in &settings.former {
        consumer = consumer.renamed_from(format!("{previous}{suffix}"));
    }
    cx.add(consumer);
}

/// How the queue of the latest queue handler is delivered. These methods
/// exist only right after a handler that takes a [`Batch`], and set how
/// that handler's queue reaches the Worker. [Cloudflare's defaults](https://developers.cloudflare.com/queues/configuration/configure-queues/#consumer-worker-configuration) hold for
/// what is not set.
impl<B, F, Q, Rest, S, T> Draft<B, F, (Q, Rest), S>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    fn settings(&mut self) -> &mut Settings {
        &mut self
            .worker
            .consumes
            .last_mut()
            .expect("a Worker with a queue handler consumes a queue")
            .settings
    }

    /// The most messages in one batch, [1 through 100](https://developers.cloudflare.com/queues/configuration/batching-retries/#batch-settings). Cloudflare's default
    /// is 10.
    pub fn batch_size(mut self, messages: u32) -> Self {
        self.settings().batch_size = Some(messages);
        self
    }

    /// The longest Cloudflare waits for a batch to fill before it delivers
    /// it, in seconds, [0 through 60](https://developers.cloudflare.com/queues/configuration/batching-retries/#batch-settings). Cloudflare's default is 5.
    pub fn batch_window(mut self, seconds: u32) -> Self {
        self.settings().batch_window = Some(seconds);
        self
    }

    /// How often a message whose batch failed, or that the handler
    /// retried, is delivered again, 0 through 100. [Cloudflare's default](https://developers.cloudflare.com/queues/configuration/configure-queues/#consumer-worker-configuration) is
    /// 3. After that it goes to the [dead-letter queue](Self::dead_letter_queue),
    /// or is dropped.
    pub fn max_retries(mut self, retries: u32) -> Self {
        self.settings().max_retries = Some(retries);
        self
    }

    /// How long a retried message waits before it is delivered again, in
    /// seconds, [0 through 86,400](https://developers.cloudflare.com/queues/configuration/batching-retries/#delay-messages).
    pub fn retry_delay(mut self, seconds: u32) -> Self {
        self.settings().retry_delay = Some(seconds);
        self
    }

    /// The most batches of this queue the Worker handles at once, 1
    /// [through 250](https://developers.cloudflare.com/queues/configuration/consumer-concurrency/#limit-concurrency). Without it, Cloudflare scales to its own limit.
    pub fn max_concurrency(mut self, batches: u32) -> Self {
        self.settings().max_concurrency = Some(batches);
        self
    }

    /// Send messages that ran out of retries to the queue `D`, which
    /// carries the same messages. Without one, [they are dropped](https://developers.cloudflare.com/queues/configuration/batching-retries/#delivery-failure).
    pub fn dead_letter_queue<D>(mut self) -> Self
    where
        D: Declare<Resource = Queue<T>> + Default + 'static,
    {
        self.settings().dead_letter = Some(|cx| cx.resolve::<D>().name.clone());
        self
    }

    /// Take over this queue's consumer from the Worker that consumed the
    /// queue before, by that Worker's ID, relative to this Worker's scope;
    /// a leading slash starts at the root of the stack. Call it repeatedly
    /// with the most recent Worker first.
    ///
    /// Spelter [updates the existing consumer](https://developers.cloudflare.com/api/queues/consumers/methods/replace/) to target this Worker.
    /// Renaming the same Worker preserves its consumers without this method.
    pub fn consumer_renamed_from(mut self, previous: impl Into<String>) -> Self {
        self.settings().former.push(previous.into());
        self
    }
}

#[doc(hidden)]
pub struct Delivered {
    pub(crate) queue: String,
    items: std::rc::Rc<Vec<Item>>,
}

struct Item {
    id: String,
    attempts: u32,
    body: serde_json::Value,
    handle: Option<::worker::Message<serde_json::Value>>,
}

impl Delivered {
    #[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
    pub(crate) fn new(batch: ::worker::MessageBatch<serde_json::Value>) -> Self {
        use ::worker::MessageExt;
        let items = batch
            .iter()
            .filter_map(|message| match message {
                Ok(message) => Some(Item {
                    id: message.id(),
                    attempts: message.attempts(),
                    body: message.body().clone(),
                    handle: Some(message),
                }),
                Err(error) => {
                    ::worker::console_error!("a queue message could not be read: {error}");
                    None
                }
            })
            .collect();
        Delivered {
            queue: batch.queue(),
            items: std::rc::Rc::new(items),
        }
    }
}

/// A batch of messages from the queue `Q`, as Cloudflare delivers them.
///
/// A Worker whose handler takes one is `Q`'s consumer. The handler returns
/// `spelter::Result<()>`. When it returns `Ok`, every message is
/// acknowledged except those it retried. On failure, unacknowledged messages
/// are [subject to the retry limit](https://developers.cloudflare.com/queues/configuration/batching-retries/#delivery-failure). Acknowledge or retry one
/// message with [`Message::ack`] and [`Message::retry`]; the first of the
/// two wins, as [Cloudflare documents](https://developers.cloudflare.com/queues/configuration/batching-retries/).
/// [`Batch::process`] does this for each message.
///
/// A Lambda function's `sqs::Batch` reads the same way.
pub struct Batch<Q> {
    delivered: Delivered,
    marks: Marks,
    queue: PhantomData<fn() -> Q>,
}

#[derive(Clone, Default)]
struct Marks(std::rc::Rc<std::cell::RefCell<Vec<(String, bool)>>>);

impl Marks {
    fn mark(&self, id: &str, retry: bool) -> bool {
        let mut marks = self.0.borrow_mut();
        if marks.iter().any(|(marked, _)| marked == id) {
            return false;
        }
        marks.push((id.to_owned(), retry));
        true
    }
}

impl<Q, T> Batch<Q>
where
    Q: Declare<Resource = Queue<T>>,
{
    /// A batch of these messages, to call a consumer in a test. The IDs
    /// are their positions. A clone sees what the handler said of each
    /// message: [`Batch::retried`].
    pub fn new(messages: impl IntoIterator<Item = T>) -> Self
    where
        T: Serialize,
    {
        let items = messages
            .into_iter()
            .enumerate()
            .map(|(index, body)| Item {
                id: index.to_string(),
                attempts: 1,
                body: serde_json::to_value(body).unwrap_or_default(),
                handle: None,
            })
            .collect();
        Batch {
            delivered: Delivered {
                queue: String::new(),
                items: std::rc::Rc::new(items),
            },
            marks: Marks::default(),
            queue: PhantomData,
        }
    }

    /// The name of the queue the batch came from.
    pub fn queue_name(&self) -> &str {
        &self.delivered.queue
    }

    /// The number of messages.
    pub fn len(&self) -> usize {
        self.delivered.items.len()
    }

    /// True when there are no messages.
    pub fn is_empty(&self) -> bool {
        self.delivered.items.is_empty()
    }

    /// The IDs of the messages the handler retried, in the order it did.
    pub fn retried(&self) -> Vec<String> {
        self.marks
            .0
            .borrow()
            .iter()
            .filter(|(_, retry)| *retry)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Each message, its body decoded as `T`. A body that is not a `T` is
    /// an error for that message alone.
    pub fn messages(&self) -> impl Iterator<Item = spelter::Result<Message<'_, T>>>
    where
        T: DeserializeOwned,
    {
        self.delivered.items.iter().map(|item| {
            let body = serde_json::from_value(item.body.clone()).map_err(|error| {
                spelter::Error::invalid(format!(
                    "queue message {} is not a {}: {error}",
                    item.id,
                    std::any::type_name::<T>()
                ))
            })?;
            Ok(Message {
                id: item.id.clone(),
                attempts: item.attempts,
                body,
                item,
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
    /// # use spelter_cloudflare::queues;
    /// # #[derive(serde::Serialize, serde::Deserialize)]
    /// # pub struct Change { key: String }
    /// # declare! { pub Changes: queues::Queue<Change> = queues::Queue::new("Changes"); }
    /// async fn consume(_deps: &(), batch: queues::Batch<Changes>) -> Result<()> {
    ///     batch
    ///         .process(|message| async move {
    ///             spelter_cloudflare::log!("{} changed", message.body.key);
    ///             Ok(())
    ///         })
    ///         .await
    /// }
    /// ```
    pub async fn process<F, Fut>(&self, mut process: F) -> spelter::Result<()>
    where
        T: DeserializeOwned,
        F: FnMut(Message<'_, T>) -> Fut,
        Fut: std::future::Future<Output = spelter::Result<()>>,
    {
        for (item, message) in self.delivered.items.iter().zip(self.messages()) {
            let message = match message {
                Ok(message) => message,
                Err(error) => {
                    crate::log!("{error}; it is retried");
                    retry(item, &self.marks);
                    continue;
                }
            };
            let id = message.id.clone();
            match process(message).await {
                Ok(()) => ack(item, &self.marks),
                Err(error) => {
                    crate::log!("queue message {id} failed: {error}; it is retried");
                    retry(item, &self.marks);
                }
            }
        }
        Ok(())
    }
}

impl<Q> Clone for Batch<Q> {
    fn clone(&self) -> Self {
        Batch {
            delivered: Delivered {
                queue: self.delivered.queue.clone(),
                items: self.delivered.items.clone(),
            },
            marks: self.marks.clone(),
            queue: PhantomData,
        }
    }
}

fn ack(item: &Item, marks: &Marks) {
    use ::worker::MessageExt;
    if marks.mark(&item.id, false)
        && let Some(handle) = &item.handle
    {
        handle.ack();
    }
}

fn retry(item: &Item, marks: &Marks) {
    use ::worker::MessageExt;
    if marks.mark(&item.id, true)
        && let Some(handle) = &item.handle
    {
        handle.retry();
    }
}

/// One message of a [`Batch`], its body decoded.
pub struct Message<'a, T> {
    /// The ID Cloudflare gave the message.
    pub id: String,
    /// How many times it has been delivered, [this time included](https://developers.cloudflare.com/queues/configuration/javascript-apis/#message).
    pub attempts: u32,
    /// The message.
    pub body: T,
    item: &'a Item,
    marks: &'a Marks,
}

impl<T> Message<'_, T> {
    /// Acknowledge the message, so that it is not delivered again even if
    /// the handler later fails. Ignored if the message was [retried first](https://developers.cloudflare.com/queues/configuration/batching-retries/#explicit-acknowledgement-and-retries).
    pub fn ack(&self) {
        ack(self.item, self.marks);
    }

    /// Deliver the message again later, even if the handler succeeds.
    /// Ignored if the message was [acknowledged first](https://developers.cloudflare.com/queues/configuration/batching-retries/#explicit-acknowledgement-and-retries).
    pub fn retry(&self) {
        retry(self.item, self.marks);
    }
}

impl<Q, T> Trigger for Batch<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Slot = slot::Batches<Q>;
    type Out = ();

    fn attach<B: 'static>(worker: &mut Worker<B>, respond: worker::Respond<B, Self, ()>) {
        let delivered: worker::Respond<B, Delivered, ()> =
            Arc::new(responder(move |given: &B, delivered: Delivered| {
                respond(
                    given,
                    Batch {
                        delivered,
                        marks: Marks::default(),
                        queue: PhantomData,
                    },
                )
            }));
        let key = binding_name_of::<Q>();
        worker.handlers.queues.push((key.clone(), delivered));
        worker.consumes.push(Consumption {
            key,
            name: declared_name::<Q>(),
            queue_type: std::any::type_name::<Q>(),
            settings: Settings::default(),
            grant: consume_grant::<Q, T>,
            declare: declare_consumer::<Q, T>,
        });
    }
}

fn responder<B, C>(respond: C) -> C
where
    C: for<'a> Fn(&'a B, Delivered) -> LocalBoxFuture<'a, spelter::Result<()>>,
{
    respond
}

impl<Q, T> Answer<Batch<Q>> for spelter::Result<()>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    fn answer(self) -> spelter::Result<()> {
        self
    }
}
