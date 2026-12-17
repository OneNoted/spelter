//! Cloudflare Queues: a queue that carries one message type, the
//! capability to send to it, and a Worker that consumes it.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{queues, worker::{self, Request, Response, Worker}};
//!
//! #[derive(serde::Serialize, serde::Deserialize)]
//! pub struct Change {
//!     pub key: String,
//! }
//!
//! declare! {
//!     pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
//!     pub Api: Worker<Producer> = Worker::new("Api").handler(fetch).handler(consume);
//! }
//!
//! #[derive(Bindings)]
//! pub struct Producer {
//!     changes: queues::Send<Changes>,
//! }
//!
//! async fn fetch(deps: &Producer, request: Request) -> worker::Result<Response> {
//!     deps.changes.send(&Change { key: request.path().into() }).await?;
//!     Ok(Response::ok("queued"))
//! }
//!
//! async fn consume(_: &Producer, batch: queues::Batch<Changes>) -> worker::Result<()> {
//!     for message in batch.messages() {
//!         let message = message?;
//!         println!("{} changed", message.body.key);
//!         message.ack();
//!     }
//!     Ok(())
//! }
//! ```
//!
//! A Worker whose handler takes a [`Batch<Q>`] is `Q`'s consumer: adding
//! it subscribes it, and the plan says it may consume `Q`.

use std::marker::PhantomData;
use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Data, Declaration, Given, Grant, Input};

use crate::binding::{Allow, binding_name_of};
use crate::worker::{self, Answer, Env, Error, Handlers, Trigger, Worker, slot};

/// What a deployed queue reports.
#[spelter::attrs]
pub struct QueueAttrs {
    /// The queue's name.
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
    /// Seconds every message waits before delivery. Cloudflare's default
    /// if omitted.
    #[serde(default)]
    pub delivery_delay: Option<u32>,
    /// Seconds an unconsumed message is kept. Cloudflare's default if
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
/// A Cloudflare producer binding can only send; it cannot read or delete
/// messages. The binding is named after `Q`.
pub struct Send<Q> {
    queue: ::worker::Queue,
    target: PhantomData<fn() -> Q>,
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
            queue: env.queue(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?,
            target: PhantomData,
        })
    }
}

impl<Q, T> Send<Q>
where
    Q: Declare<Resource = Queue<T>>,
    T: Serialize,
{
    /// Send one message.
    pub async fn send(&self, message: &T) -> worker::Result<()> {
        Ok(self.queue.send(message).await?)
    }

    /// Send several messages in one call.
    pub async fn send_batch(&self, messages: impl IntoIterator<Item = T>) -> worker::Result<()> {
        let batch = ::worker::BatchMessageBuilder::new()
            .messages(messages)
            .build();
        Ok(self.queue.send_batch(batch).await?)
    }
}

/// What a consumer asks for: Cloudflare delivers `Q`'s batches to the
/// Worker. It is not a client.
struct Consume<Q>(PhantomData<fn() -> Q>);

impl<Q, T> Bindings<Worker> for Consume<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let queue = cx.resolve::<Q>();
        Ok(
            Grant::new("Cloudflare.Queue.Consume", binding_name_of::<Q>())
                .may("consume", &queue)
                .allow(Input::fields([
                    ("type", Input::from("queue_consumer".to_owned()).erase()),
                    ("queue_name", Input::from(&queue.name).erase()),
                    ("queue_id", Input::from(&queue.id).erase()),
                ])),
        )
    }

    async fn connect(_: String, _: &Env) -> spelter::Result<Self> {
        Ok(Consume(PhantomData))
    }
}

fn consume<Q, T>(cx: &Scope) -> spelter::Result<Given>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    Given::of::<Worker, Consume<Q>>(cx)
}

/// A batch as Cloudflare delivered it, before it is read as a queue's
/// messages.
#[doc(hidden)]
pub struct Delivered {
    queue: String,
    items: Vec<Item>,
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
            items,
        }
    }
}

/// A batch of messages from the queue `Q`, as Cloudflare delivers them.
///
/// A Worker whose handler takes one is `Q`'s consumer. Each message is
/// acknowledged when the handler returns `Ok`, unless it was retried; an
/// error retries the whole batch. Acknowledge or retry one message with
/// [`Message::ack`] and [`Message::retry`].
pub struct Batch<Q> {
    delivered: Delivered,
    queue: PhantomData<fn() -> Q>,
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
                items,
            },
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

    /// Each message, its body decoded as `T`. A body that is not a `T` is
    /// an error for that message alone.
    pub fn messages(&self) -> impl Iterator<Item = worker::Result<Message<'_, T>>>
    where
        T: DeserializeOwned,
    {
        self.delivered.items.iter().map(|item| {
            let body = serde_json::from_value(item.body.clone()).map_err(|error| {
                format!(
                    "queue message {} is not a {}: {error}",
                    item.id,
                    std::any::type_name::<T>()
                )
            })?;
            Ok(Message {
                id: item.id.clone(),
                attempts: item.attempts,
                body,
                item,
            })
        })
    }
}

/// One message of a [`Batch`], its body decoded.
pub struct Message<'a, T> {
    /// The ID Cloudflare gave the message.
    pub id: String,
    /// How many times it has been delivered, this time included.
    pub attempts: u32,
    /// The message.
    pub body: T,
    item: &'a Item,
}

impl<T> Message<'_, T> {
    /// Acknowledge the message, so that it is not delivered again even if
    /// the handler later fails.
    pub fn ack(&self) {
        use ::worker::MessageExt;
        if let Some(handle) = &self.item.handle {
            handle.ack();
        }
    }

    /// Deliver the message again later, even if the handler succeeds.
    pub fn retry(&self) {
        use ::worker::MessageExt;
        if let Some(handle) = &self.item.handle {
            handle.retry();
        }
    }
}

impl<Q, T> Trigger for Batch<Q>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    type Slot = slot::QueueBatch;
    type Out = ();

    fn attach<B: 'static>(handlers: &mut Handlers<B>, respond: worker::Respond<B, Self, ()>) {
        let delivered: worker::Respond<B, Delivered, ()> =
            Arc::new(responder(move |given: &B, delivered: Delivered| {
                respond(
                    given,
                    Batch {
                        delivered,
                        queue: PhantomData,
                    },
                )
            }));
        handlers.queue = Some(delivered);
        handlers.add_delivery("consume", consume::<Q, T>);
    }
}

fn responder<B, C>(respond: C) -> C
where
    C: for<'a> Fn(&'a B, Delivered) -> LocalBoxFuture<'a, worker::Result<()>>,
{
    respond
}

impl<Q, T, Err> Answer<Batch<Q>> for std::result::Result<(), Err>
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
    Err: Into<Error>,
{
    fn answer(self) -> worker::Result<()> {
        self.map_err(Into::into)
    }
}

impl<Q, T> Answer<Batch<Q>> for ()
where
    Q: Declare<Resource = Queue<T>> + Default + 'static,
    T: 'static,
{
    fn answer(self) -> worker::Result<()> {
        Ok(())
    }
}
