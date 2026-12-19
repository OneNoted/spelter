//! Workers: code from this program, run by Cloudflare.
//!
//! A Worker is a resource built from handlers. Each handler is a plain
//! `async fn` whose first argument is what the Worker is given, a struct
//! of capabilities, and whose second is the event. The event chooses what
//! starts the Worker:
//!
//! - [`Request`]: HTTP, from a service binding, a custom domain or its
//!   `workers.dev` address.
//! - [`queues::Batch<Q>`](crate::queues::Batch): messages from the queue
//!   `Q`. Adding the Worker makes it the consumer of `Q`. A Worker can
//!   consume several queues, with one handler for each.
//! - [`cron::Tick`](crate::cron::Tick): a schedule, set with
//!   [`Draft::cron`].
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{kv, worker::{Request, Response, Worker}};
//!
//! declare! {
//!     pub Notes: kv::Namespace = kv::Namespace::new("Notes");
//!     pub Api: Worker<ApiDeps> = Worker::new("Api").handler(fetch);
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     notes: kv::Store<Notes>,
//! }
//!
//! async fn fetch(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     let note = deps.notes.get(request.path()).await?;
//!     Ok(Response::ok(note.unwrap_or_default()))
//! }
//! ```
//!
//! A Worker has at most one handler per type of event, and at least one:
//! a second HTTP handler, a second handler for one queue, or a Worker with
//! none, does not compile.
//! Several Workers in one stack are one module: Cloudflare tells the
//! module which Worker it is, and the module runs that one's handlers.

use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use spelter::futures::future::LocalBoxFuture;
use spelter::key::{False, Holds, Keyed};
use spelter::prelude::*;
use spelter::{Bindings, Data, Declaration, Given, Host, Run};

mod http;
#[cfg(all(target_arch = "wasm32", spelter_function))]
mod runtime;
mod service;

pub use self::http::{Body, Request, Response};
pub use ::http::{Method, StatusCode, header};
pub use ::worker::Env;
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub use ::worker::js_sys;
pub use service::{SERVICE_ORIGIN, Service};

use crate::binding::Allow;
use crate::cron::Tick;
use crate::queues::{Consumption, Delivered};

/// A capability asks a Worker to be given a binding: what Cloudflare puts
/// in the Worker's environment under a name, and the code reads from
/// [`Env`].
impl Host for Worker {
    type Allow = Allow;
    type Env = Env;
}

/// The bindings of a Worker that has no handler yet. A Worker without a
/// handler is not a resource.
pub struct NoHandler(());

/// How the runtime reaches a handler: borrow what the Worker was given,
/// hand it one event, and get back what Cloudflare receives.
#[doc(hidden)]
pub type Respond<B, E, O> =
    Arc<dyn for<'a> Fn(&'a B, E) -> LocalBoxFuture<'a, spelter::Result<O>> + Send + Sync>;

/// What a Worker's handlers are, by type of event.
#[doc(hidden)]
pub struct Handlers<B> {
    pub(crate) fetch: Option<Respond<B, Request, Response>>,
    /// One handler for each queue the Worker consumes, by the queue's
    /// key: its binding name, such as `CHANGES`.
    pub(crate) queues: Vec<(String, Respond<B, Delivered, ()>)>,
    pub(crate) scheduled: Option<Respond<B, Tick, ()>>,
}

impl<B> Default for Handlers<B> {
    fn default() -> Self {
        Handlers {
            fetch: None,
            queues: Vec::new(),
            scheduled: None,
        }
    }
}

impl<B> Clone for Handlers<B> {
    fn clone(&self) -> Self {
        Handlers {
            fetch: self.fetch.clone(),
            queues: self.queues.clone(),
            scheduled: self.scheduled.clone(),
        }
    }
}

/// A Cloudflare Worker whose code is this program.
///
/// `B` is what its handlers are given: a struct of capabilities. Build
/// one with [`Worker::new`] and [`Draft::handler`]; declare it as a type
/// with `declare!` when something else names it, such as a
/// [`Service`] binding.
///
/// A Worker is private: nothing outside the account reaches it until the
/// program asks, with [`Draft::public`], and the plan shows it.
pub struct Worker<B = NoHandler> {
    declaration: Declaration,
    pub(crate) handlers: Handlers<B>,
    crons: Vec<String>,
    domains: Vec<String>,
    /// The queues it consumes, in the order their handlers were attached.
    pub(crate) consumes: Vec<Consumption>,
    /// The wiring, worked out inside the running Worker from the same
    /// declarations the deploy used.
    #[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
    wiring: Arc<std::sync::OnceLock<spelter::Result<spelter::Wired>>>,
}

/// A Worker while its handlers are being attached. The type tracks which
/// events already have one, so that a second handler for the same event
/// does not compile. It becomes a [`Worker`] once it has at least one.
///
/// `F` and `S` say whether it has an HTTP and a scheduled handler. `Q`
/// lists the queues it consumes, the queue of the latest handler first:
/// `()` for none, `(Changes, ())` for one.
pub struct Draft<B, F = slot::Free, Q = (), S = slot::Free> {
    pub(crate) worker: Worker<B>,
    slots: Slots<F, Q, S>,
}

/// Which events a [`Draft`] handles, as types only.
type Slots<F, Q, S> = PhantomData<fn() -> (F, Q, S)>;

/// Which events a [`Draft`] handles. The names appear in the compiler's
/// message when an event is handled twice.
pub mod slot {
    use std::marker::PhantomData;

    /// No handler for this kind of event yet.
    pub struct Free;
    /// A handler for this kind of event.
    pub struct Taken;
    /// HTTP requests.
    pub struct Fetch;
    /// Batches from the queue `Q`.
    pub struct Batches<Q>(PhantomData<fn() -> Q>);
    /// A schedule.
    pub struct Schedule;
}

// `new` gives the builder a Worker becomes once it has a handler, as
// `lambda::Function::new` gives a function without one.
#[allow(clippy::new_ret_no_self)]
impl Worker {
    /// A Worker with this ID. Give it its code with [`Draft::handler`].
    ///
    /// Everything but the handlers has a default: Cloudflare's
    /// compatibility date that this version of Spelter was checked
    /// against, private, Cloudflare's default limits.
    pub fn new<B: Bindings<Worker>>(id: impl Into<String>) -> Draft<B> {
        let mut declaration = Declaration::new(id);
        declaration.set::<String>("compatibility_date", COMPATIBILITY_DATE);
        #[cfg(not(spelter_function))]
        declaration.set::<spelter::Artifact>("module", crate::build::module::<B>());
        Draft {
            worker: Worker {
                declaration,
                handlers: Handlers::default(),
                crons: Vec::new(),
                domains: Vec::new(),
                consumes: Vec::new(),
                wiring: Arc::default(),
            },
            slots: PhantomData,
        }
    }
}

/// The compatibility date of a Worker that does not choose one.
pub const COMPATIBILITY_DATE: &str = "2026-10-01";

/// An async function from what a Worker is given and one event to an
/// answer: the shape of every handler.
///
/// It is implemented for `async fn(&B, E) -> T` and async closures of
/// that shape.
pub trait Handler<'a, B: 'a, E>: Fn(&'a B, E) -> <Self as Handler<'a, B, E>>::Future {
    /// The future one call returns.
    type Future: Future<Output = Self::Reply> + 'a;
    /// What the handler answers with.
    type Reply;
}

impl<'a, B: 'a, E, F, Fut> Handler<'a, B, E> for F
where
    F: Fn(&'a B, E) -> Fut,
    Fut: Future + 'a,
{
    type Future = Fut;
    type Reply = Fut::Output;
}

/// What starts a Worker: the type of a handler's second argument.
///
/// - [`Request`], HTTP.
/// - [`queues::Batch<Q>`](crate::queues::Batch), messages from the queue
///   `Q`. The Worker becomes `Q`'s consumer, and the plan says it may
///   consume `Q`. A Worker takes one such handler for each queue.
/// - [`cron::Tick`](crate::cron::Tick), the Worker's schedule.
#[diagnostic::on_unimplemented(
    message = "a Worker cannot be started with `{Self}`",
    label = "not an event a Worker handles",
    note = "an HTTP handler takes `worker::Request`, a queue consumer takes `queues::Batch<Q>`, and a scheduled handler takes `cron::Tick`"
)]
pub trait Trigger: Sized + 'static {
    /// Which kind of event this is.
    #[doc(hidden)]
    type Slot;
    /// What Cloudflare receives back.
    #[doc(hidden)]
    type Out: 'static;

    #[doc(hidden)]
    fn attach<B: 'static>(worker: &mut Worker<B>, respond: Respond<B, Self, Self::Out>);
}

/// What a handler of the event `E` returns: [`spelter::Result`], as on
/// every host.
///
/// - HTTP: `spelter::Result<T>`, where `T` is a [`Response`] or text. An
///   error answers 500 and is logged.
/// - A batch or a tick: `spelter::Result<()>`. An error fails the run; for
///   a batch, every message the handler did not acknowledge is delivered
///   again.
#[diagnostic::on_unimplemented(
    message = "a handler of `{E}` cannot return `{Self}`",
    label = "not an answer to this event",
    note = "a handler returns `spelter::Result<T>`: an HTTP handler `spelter::Result<Response>`, and a queue or scheduled handler `spelter::Result<()>`"
)]
pub trait Answer<E: Trigger>: Sized {
    #[doc(hidden)]
    fn answer(self) -> spelter::Result<E::Out>;
}

impl Trigger for Request {
    type Slot = slot::Fetch;
    type Out = Response;

    fn attach<B: 'static>(worker: &mut Worker<B>, respond: Respond<B, Self, Response>) {
        worker.handlers.fetch = Some(respond);
    }
}

impl<T: Into<Response>> Answer<Request> for spelter::Result<T> {
    fn answer(self) -> spelter::Result<Response> {
        self.map(Into::into)
    }
}

/// A [`Draft`] that can take a handler for `Slot`: one that does not have
/// one yet.
#[diagnostic::on_unimplemented(
    message = "this Worker already has a handler for `{Slot}`",
    label = "a second handler for the same kind of event",
    note = "a Worker has one handler per type of event, and one per queue; route inside that handler instead"
)]
pub trait Fill<Slot> {
    /// The draft once it has the handler.
    type Then;
    #[doc(hidden)]
    fn fill(self) -> Self::Then;
}

// Each implementation stays out of the compiler's suggestions, so that a
// second handler is told only that the Worker has one.
#[diagnostic::do_not_recommend]
impl<B, Q, S> Fill<slot::Fetch> for Draft<B, slot::Free, Q, S> {
    type Then = Draft<B, slot::Taken, Q, S>;
    fn fill(self) -> Self::Then {
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

#[diagnostic::do_not_recommend]
impl<B, F, Q> Fill<slot::Schedule> for Draft<B, F, Q, slot::Free> {
    type Then = Draft<B, F, Q, slot::Taken>;
    fn fill(self) -> Self::Then {
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

/// A queue's handler joins the list, unless the list holds the queue
/// already: the compiler compares the keys `declare!` gives each queue,
/// and a second handler for one queue is refused with [`Fill`]'s message.
#[diagnostic::do_not_recommend]
impl<B, F, Q, S, Queue> Fill<slot::Batches<Queue>> for Draft<B, F, Q, S>
where
    Queue: Keyed,
    Q: Holds<Queue>,
    <Q as Holds<Queue>>::Out: NewQueue<Queue>,
{
    type Then = Draft<B, F, (Queue, Q), S>;
    fn fill(self) -> Self::Then {
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

/// Holds for a queue the Worker has no handler for yet: the list of its
/// queues does not hold the queue's key.
pub trait NewQueue<Queue> {}

impl<Queue> NewQueue<Queue> for False {}

/// A set of handler kinds with at least one handler: what a Worker needs
/// to be declared.
#[diagnostic::on_unimplemented(
    message = "a Worker needs a handler",
    label = "this Worker has no handler",
    note = "attach one with `.handler(f)`, where `f` is an `async fn(&Deps, Request) -> spelter::Result<Response>` or another event"
)]
pub trait Handled {}

impl<Q, S> Handled for (slot::Taken, Q, S) {}
impl<Queue, Rest, S> Handled for (slot::Free, (Queue, Rest), S) {}
impl Handled for (slot::Free, (), slot::Taken) {}

impl<B: 'static, F, Q, S> Draft<B, F, Q, S> {
    /// Attach a handler: a plain `async fn` whose first argument is what
    /// the Worker is given and whose second is the event. The event
    /// chooses the trigger; see [`Trigger`]. What the handler may return
    /// depends on it; see [`Answer`].
    pub fn handler<E, H, O>(self, handler: H) -> <Self as Fill<E::Slot>>::Then
    where
        E: Trigger,
        Self: Fill<E::Slot>,
        H: for<'a> Handler<'a, B, E, Reply = O> + Send + Sync + 'static,
        O: Answer<E> + 'static,
    {
        let handler = Arc::new(handler);
        let respond: Respond<B, E, E::Out> = Arc::new(responder(move |given: &B, event: E| {
            let handler = handler.clone();
            Box::pin(async move { (*handler)(given, event).await.answer() })
        }));
        let mut draft = self;
        E::attach(&mut draft.worker, respond);
        let events = draft.worker.events();
        draft
            .worker
            .declaration
            .set::<Vec<String>>("events", events);
        draft.fill()
    }

    /// The Cloudflare compatibility date, which pins runtime behavior.
    pub fn compatibility_date(mut self, date: &str) -> Self {
        self.worker
            .declaration
            .set::<String>("compatibility_date", date.to_owned());
        self
    }

    /// The most CPU time one invocation may use, in milliseconds.
    pub fn cpu_ms(mut self, milliseconds: u32) -> Self {
        self.worker.declaration.set::<u32>("cpu_ms", milliseconds);
        self
    }

    /// The most subrequests one invocation may make.
    pub fn subrequests(mut self, count: u32) -> Self {
        self.worker.declaration.set::<u32>("subrequests", count);
        self
    }

    /// Keep the Worker's log lines on Cloudflare, or not. Invocation logs
    /// stay off. Omit to keep Cloudflare's default.
    pub fn logs(mut self, enabled: bool) -> Self {
        self.worker.declaration.set::<bool>("logs", enabled);
        self
    }
}

/// What every resource declaration accepts, on a Worker whose handlers
/// are still being attached: the same as [`spelter::ResourceExt`].
impl<B: Bindings<Worker>, F, Q, S> Draft<B, F, Q, S> {
    fn with(mut self, change: impl FnOnce(Worker<B>) -> Worker<B>) -> Self {
        self.worker = change(self.worker);
        self
    }

    /// The ID: the name of the Worker within its scope.
    pub fn id(&self) -> &str {
        self.worker.declaration.id()
    }

    /// Select a configuration registered with `Stack::provide_as`.
    pub fn provider(self, name: impl Into<String>) -> Self {
        self.with(|worker| worker.provider(name))
    }

    /// Deploy this Worker through the local provider registered on the
    /// stack.
    pub fn local(self) -> Self {
        self.with(ResourceExt::local)
    }

    /// Use the normal provider, even in a local scope.
    pub fn remote(self) -> Self {
        self.with(ResourceExt::remote)
    }

    /// Claim state under a previous ID relative to the current scope. Its
    /// domains and queue consumers are renamed with it.
    pub fn renamed_from(self, previous: impl Into<String>) -> Self {
        self.with(|worker| worker.renamed_from(previous))
    }

    /// Allow adoption of [queue consumers](https://developers.cloudflare.com/queues/configuration/configure-queues/). The script still needs its ownership tag.
    pub fn adopt(self) -> Self {
        self.with(ResourceExt::adopt)
    }

    /// Set whether to adopt companions such as [queue consumers](https://developers.cloudflare.com/queues/configuration/configure-queues/).
    pub fn adopt_if(self, adopt: bool) -> Self {
        self.with(|worker| worker.adopt_if(adopt))
    }

    /// Refuse to delete or replace the Worker, its domains and consumers.
    pub fn protect(self) -> Self {
        self.with(ResourceExt::protect)
    }

    /// Protect the Worker, or not.
    pub fn protect_if(self, protect: bool) -> Self {
        self.with(|worker| worker.protect_if(protect))
    }

    /// Leave the Worker, its domains and consumers in place when they
    /// leave the stack.
    pub fn retain(self) -> Self {
        self.with(ResourceExt::retain)
    }

    /// Retain the Worker, or not.
    pub fn retain_if(self, retain: bool) -> Self {
        self.with(|worker| worker.retain_if(retain))
    }

    /// Delete the Worker when it leaves the stack, whatever its scope says.
    pub fn destroy(self) -> Self {
        self.with(ResourceExt::destroy)
    }
}

impl<B: 'static, Q, S> Draft<B, slot::Taken, Q, S> {
    /// Serve the Worker on the internet at its `workers.dev` address. Only
    /// a Worker with an HTTP handler can be public. Without this, a
    /// Worker is reached only through service bindings and its triggers.
    pub fn public(mut self) -> Self {
        self.worker.declaration.set::<bool>("public", true);
        self
    }

    /// Serve the Worker at this hostname, in a zone of the account: the
    /// apex of the zone or any name below it, such as `api.example.com`.
    /// Cloudflare manages the DNS record and the certificate. The plan
    /// shows the domain as a resource of its own.
    pub fn domain(mut self, hostname: &str) -> Self {
        self.worker.domains.push(hostname.to_owned());
        self
    }
}

/// What a deployed domain reports.
#[spelter::attrs]
pub struct DomainAttrs {
    /// The domain's ID on Cloudflare, or a local stand-in's.
    pub id: String,
    /// `https://` and the hostname.
    pub url: String,
    /// The zone the hostname is in. `None` in local Wrangler.
    #[serde(default)]
    pub zone_id: Option<String>,
    /// The account it is in. `None` in local Wrangler.
    #[serde(default)]
    pub account_id: Option<String>,
    /// The script it routes to.
    pub worker: String,
}

/// A hostname that routes to a Worker. A Worker with
/// [`Draft::domain`] declares one beside itself.
///
/// A domain is this stack's when it routes to a script that carries the
/// owner tag of the Worker it goes with.
#[spelter::resource("Cloudflare.Worker.Domain", attrs = DomainAttrs, provider = crate::Cloudflare)]
pub struct Domain {
    /// The hostname. Changing it replaces the domain.
    #[prop(required, immutable)]
    pub hostname: String,
    /// The script the hostname routes to.
    #[prop(required)]
    pub worker: String,
    /// The owner tag of that script.
    #[prop(required)]
    pub owner: String,
}

impl<B: 'static, F, Q> Draft<B, F, Q, slot::Taken> {
    /// Run the scheduled handler on this cron schedule, in UTC, such as
    /// `*/5 * * * *`. Call again for more than one schedule; the handler's
    /// [`Tick`] says which one fired.
    pub fn cron(mut self, schedule: &str) -> Self {
        self.worker.crons_push(schedule);
        self
    }
}

impl<B> Worker<B> {
    fn crons_push(&mut self, schedule: &str) {
        self.crons.push(schedule.to_owned());
        self.declaration
            .set::<Vec<String>>("crons", self.crons.clone());
    }
}

/// Settle a closure's signature as one that works for every borrow.
fn responder<B, E, O, C>(respond: C) -> C
where
    C: for<'a> Fn(&'a B, E) -> LocalBoxFuture<'a, spelter::Result<O>>,
{
    respond
}

impl<B, F, Q, S> spelter::Declare for Draft<B, F, Q, S>
where
    B: Bindings<Worker>,
    (F, Q, S): Handled,
{
    type Resource = Worker<B>;

    fn declare(self, _: &spelter::StackInfo) -> Worker<B> {
        self.worker
    }
}

impl<B, F, Q, S> From<Draft<B, F, Q, S>> for Worker<B>
where
    (F, Q, S): Handled,
{
    fn from(draft: Draft<B, F, Q, S>) -> Self {
        draft.worker
    }
}

impl<B> Worker<B> {
    fn events(&self) -> Vec<String> {
        [
            ("fetch", self.handlers.fetch.is_some()),
            ("queue", !self.handlers.queues.is_empty()),
            ("scheduled", self.handlers.scheduled.is_some()),
        ]
        .into_iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| name.to_owned())
        .collect()
    }
}

/// What a deployed Worker reports.
#[spelter::attrs]
pub struct WorkerAttrs {
    /// The script's name on Cloudflare, or in local Wrangler.
    pub name: String,
    /// Its public address, if it has one.
    pub url: Option<String>,
    /// The content digest of what was deployed: the module and settings.
    pub digest: String,
    /// The tag that marks the script as this stack's: `spelter-owner-`
    /// and the Worker's instance.
    #[serde(default)]
    pub owner: String,
    /// The name a service binding calls it by: its name when it has an
    /// HTTP handler, `None` when it has none.
    #[serde(default)]
    pub service: Option<String>,
    /// The version Cloudflare serves. `None` in local Wrangler.
    #[serde(default)]
    pub version: Option<String>,
    /// The account it is in. `None` in local Wrangler.
    #[serde(default)]
    pub account_id: Option<String>,
    /// The generated Wrangler configuration, in local development.
    #[serde(default)]
    pub config: Option<String>,
    /// Served on the internet at its `workers.dev` address.
    #[serde(default)]
    pub public: bool,
    /// In local development, the digest of the recorded AI calls the
    /// Worker answers from, so that editing them reloads it.
    #[serde(default)]
    pub fixtures: Option<String>,
}

/// The props of a [`Worker`] as its provider reads them.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkerProps {
    /// The built module every Worker of the stack runs.
    pub module: spelter::Artifact,
    /// Cloudflare's compatibility date.
    pub compatibility_date: String,
    /// The kinds of event the Worker handles.
    #[serde(default)]
    pub events: Vec<String>,
    /// Cron schedules for the scheduled handler.
    #[serde(default)]
    pub crons: Vec<String>,
    /// Served at its `workers.dev` address.
    #[serde(default)]
    pub public: bool,
    #[serde(default)]
    pub logs: Option<bool>,
    #[serde(default)]
    pub cpu_ms: Option<u32>,
    #[serde(default)]
    pub subrequests: Option<u32>,
}

/// Where a trigger's own grant goes beside the handler's bindings. Neither
/// can be the name of a Rust field.
pub(crate) const DELIVERY_FIELD: &str = "@trigger";
const HANDLER_FIELD: &str = "@handler";

impl<B> Resource for Worker<B>
where
    B: Bindings<Worker>,
{
    const TYPE: &'static str = "Cloudflare.Worker";
    const ORIGIN: &'static str = env!("CARGO_PKG_NAME");
    type Props = WorkerProps;
    type Secrets = ();
    type Attrs = WorkerAttrs;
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

    /// The handlers' bindings, and beside them what the triggers need:
    /// for each queue it consumes, the queue and how it is delivered.
    fn given(&self, cx: &Scope) -> spelter::Result<Given> {
        let handler = Given::of::<Worker, B>(cx)?;
        // Every name the Worker is given, checked before anything is
        // written. The deploy checks again with what it resolved.
        #[cfg(not(spelter_function))]
        crate::binding::check_known(&handler.known_allow())?;
        let mut deliveries = Given::default();
        for (index, consumption) in self.consumes.iter().enumerate() {
            if let Some(other) = self.consumes[..index]
                .iter()
                .find(|other| other.key == consumption.key)
            {
                return Err(spelter::Error::invalid(format!(
                    "the Worker consumes two queues named {} ({} and {}); a queue handler is found by that name, so rename one of the declarations",
                    consumption.key, other.queue_type, consumption.queue_type
                )));
            }
            deliveries = deliveries.join(consumption.grant(cx)?.nest(&consumption.key)?)?;
        }
        if deliveries.is_empty() {
            return Ok(handler);
        }
        let handler = if handler.is_single() {
            handler.nest(HANDLER_FIELD)?
        } else {
            handler
        };
        handler.join(deliveries.nest(DELIVERY_FIELD)?)
    }

    /// Its domains and the consumer of each queue it handles, declared as
    /// it was: `ApiDomain`, `ApiDomain2` and `ApiChangesConsumer` for the
    /// Worker `Api`.
    fn companions(&self, cx: &Scope, this: &Handle<Self>) {
        let id = this.id().rsplit('/').next().unwrap_or_default();
        for (index, hostname) in self.domains.iter().enumerate() {
            let suffix = if index == 0 {
                String::new()
            } else {
                (index + 1).to_string()
            };
            cx.add(Domain::new(
                format!("{id}Domain{suffix}"),
                hostname.as_str(),
                &this.name,
                &this.owner,
            ));
        }
        for consumption in &self.consumes {
            consumption.declare(cx, this.id(), id, &this.name);
        }
        // Inside the running Worker, the wiring follows from the same
        // declarations: every binding is named after what it reaches.
        if cx.is_runtime() {
            let _ = self
                .wiring
                .set(Given::of::<Worker, B>(cx).and_then(|given| given.plain_wiring()));
        }
    }

    fn run(self) -> Option<Run> {
        #[cfg(all(target_arch = "wasm32", spelter_function))]
        {
            let wiring = self.wiring.clone();
            let handlers = self.handlers;
            Some(Box::new(move || {
                Box::pin(async move { runtime::install::<B>(handlers, wiring).await })
            }))
        }
        #[cfg(not(all(target_arch = "wasm32", spelter_function)))]
        {
            Some(Box::new(|| {
                Box::pin(async {
                    Err(spelter::Error::invalid(
                        "a Worker runs inside Cloudflare's runtime; build it with `cargo spelter dev` or deploy it",
                    ))
                })
            }))
        }
    }
}

impl<B> Clone for Worker<B> {
    fn clone(&self) -> Self {
        Worker {
            declaration: self.declaration.clone(),
            handlers: self.handlers.clone(),
            crons: self.crons.clone(),
            domains: self.domains.clone(),
            consumes: self.consumes.clone(),
            wiring: self.wiring.clone(),
        }
    }
}

impl<B, F, Q, S> Clone for Draft<B, F, Q, S> {
    fn clone(&self) -> Self {
        Draft {
            worker: self.worker.clone(),
            slots: PhantomData,
        }
    }
}

impl<B> std::fmt::Debug for Worker<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.declaration.fmt(f)
    }
}
