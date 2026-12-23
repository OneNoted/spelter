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
//!   [consume several queues](https://developers.cloudflare.com/workers/wrangler/configuration/#queues), with one handler for each.
//! - [`cron::Tick`](crate::cron::Tick): a schedule, set with
//!   [`Draft::cron`].
//! - [`tail::Events`](crate::tail::Events): what happened in other Workers.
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

use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use spelter::futures::future::LocalBoxFuture;
use spelter::key::{False, Holds, Keyed};
use spelter::prelude::*;
use spelter::{Bindings, Data, Declaration, Given, Host, Run};

#[cfg(any(test, all(target_arch = "wasm32", spelter_function)))]
mod dispatch;
mod http;
pub(crate) mod rpc;
#[cfg(all(target_arch = "wasm32", spelter_function))]
mod runtime;
mod service;

pub use self::http::{Body, Request, Response};
pub use crate::durable::On;
pub use ::http::{Method, StatusCode, header};
pub use ::worker::Env;
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub use ::worker::js_sys;
#[doc(hidden)]
pub use rpc::__private;
pub use rpc::{Calls, Entrypoint, entrypoint};
pub use service::{SERVICE_ORIGIN, Service};
pub(crate) use service::{Target, uncached, unredirected};

use crate::binding::Allow;
use crate::cron::{InUtc, Tick};
use crate::queues::{Consumption, Delivered};

impl Host for Worker {
    type Allow = Allow;
    type Env = Env;
}

/// The bindings of a Worker with no handler yet. Such a Worker is not a
/// resource.
pub struct NoHandler(());

#[doc(hidden)]
pub type Respond<B, E, O> =
    Arc<dyn for<'a> Fn(&'a B, E) -> LocalBoxFuture<'a, spelter::Result<O>> + Send + Sync>;

#[doc(hidden)]
pub struct Handlers<B> {
    pub(crate) fetch: Option<Respond<B, Request, Response>>,
    pub(crate) queues: Vec<(String, Respond<B, Delivered, ()>)>,
    pub(crate) scheduled: Option<Respond<B, Tick, ()>>,
    pub(crate) tail: Option<Respond<B, crate::tail::Events, ()>>,
    pub(crate) classes: Vec<(String, crate::durable::Start<B>)>,
    pub(crate) workflows: Vec<(String, crate::workflows::Runner<B>)>,
    pub(crate) entrypoints: Vec<(String, rpc::Answer<B>)>,
}

impl<B> Default for Handlers<B> {
    fn default() -> Self {
        Handlers {
            fetch: None,
            queues: Vec::new(),
            scheduled: None,
            tail: None,
            classes: Vec::new(),
            workflows: Vec::new(),
            entrypoints: Vec::new(),
        }
    }
}

impl<B> Clone for Handlers<B> {
    fn clone(&self) -> Self {
        Handlers {
            fetch: self.fetch.clone(),
            queues: self.queues.clone(),
            scheduled: self.scheduled.clone(),
            tail: self.tail.clone(),
            classes: self.classes.clone(),
            workflows: self.workflows.clone(),
            entrypoints: self.entrypoints.clone(),
        }
    }
}

/// A Cloudflare Worker whose code is this program.
///
/// `B` is what its handlers are given, a struct of capabilities. Build one with
/// [`Worker::new`] and [`Draft::handler`], and declare it as a type with
/// `declare!` when something else names it, such as a [`Service`] binding.
///
/// A Worker is private until the program calls [`Draft::public`], which the
/// plan shows.
pub struct Worker<B = NoHandler> {
    declaration: Declaration,
    pub(crate) handlers: Handlers<B>,
    crons: Vec<String>,
    domains: Vec<String>,
    pub(crate) consumes: Vec<Consumption>,
    pub(crate) tails: Vec<crate::tail::Consumer>,
    renamed: Vec<(Option<String>, String)>,
    containers: Vec<(&'static str, crate::container::Spec)>,
    #[cfg_attr(spelter_function, allow(dead_code))]
    compatibility_date: String,
    #[cfg_attr(spelter_function, allow(dead_code))]
    compatibility_flags: Vec<String>,
    assets: Option<crate::assets::Handling>,
    #[cfg_attr(spelter_function, allow(dead_code))]
    placement: Option<Placement>,
    #[cfg(not(spelter_function))]
    schemas: Schemas,
    #[cfg(not(spelter_function))]
    jobs: Forms,
    #[cfg_attr(spelter_function, allow(dead_code))]
    object_updates: Option<crate::durable::Updates>,
    #[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
    wiring: Arc<std::sync::OnceLock<spelter::Result<spelter::Wired>>>,
    #[cfg(not(spelter_function))]
    beside: Arc<std::sync::Mutex<Vec<crate::identity::Declared>>>,
}

/// A Worker while handlers are attached. The type tracks which events have one,
/// so a second handler for the same event does not compile, and it becomes a
/// [`Worker`] once it has one.
///
/// `F` tracks the HTTP handler and the calls the Worker answers, and `S` the
/// scheduled handler. `Q` lists the consumed queues, latest first: `()` for
/// none, `(Changes, ())` for one. `T` tracks the handler of other Workers'
/// events.
pub struct Draft<B, F = slot::Free, Q = (), S = slot::Free, T = slot::Free> {
    pub(crate) worker: Worker<B>,
    slots: Slots<F, Q, S, T>,
}

type Slots<F, Q, S, T> = PhantomData<fn() -> (F, Q, S, T)>;

/// Which events a [`Draft`] handles. These names appear in the compiler's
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
    /// The events of other Workers.
    pub struct Tail;
    /// Calls to an entrypoint, and no HTTP handler yet.
    pub struct Answers;

    #[doc(hidden)]
    pub trait Answering {
        type Then;
    }

    impl Answering for Free {
        type Then = Answers;
    }

    impl Answering for Answers {
        type Then = Answers;
    }

    impl Answering for Taken {
        type Then = Taken;
    }
}

#[allow(clippy::new_ret_no_self)]
impl Worker {
    /// A Worker with this ID. Give it its code with [`Draft::handler`].
    ///
    /// Everything but the handlers has a default: Cloudflare's
    /// compatibility date that this version of Spelter was checked
    /// against, private, [Cloudflare's default limits](https://developers.cloudflare.com/workers/platform/limits/#account-plan-limits).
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
                tails: Vec::new(),
                renamed: Vec::new(),
                containers: Vec::new(),
                compatibility_date: COMPATIBILITY_DATE.to_owned(),
                compatibility_flags: Vec::new(),
                assets: None,
                placement: None,
                #[cfg(not(spelter_function))]
                schemas: Schemas::new(),
                #[cfg(not(spelter_function))]
                jobs: Forms::new(),
                object_updates: None,
                wiring: Arc::default(),
                #[cfg(not(spelter_function))]
                beside: Arc::default(),
            },
            slots: PhantomData,
        }
    }
}

/// For a Worker that does not choose one.
pub const COMPATIBILITY_DATE: &str = "2026-10-01";

/// The shape of every handler: an async function from what a Worker is given
/// and one event to an answer. Implemented for `async fn(&B, E) -> T` and async
/// closures of that shape.
pub trait Handler<'a, B: 'a, E>: Fn(&'a B, E) -> <Self as Handler<'a, B, E>>::Future {
    type Future: Future<Output = Self::Reply> + 'a;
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
/// - HTTP: [`Request`].
/// - [`queues::Batch<Q>`](crate::queues::Batch): messages from the queue `Q`.
///   The Worker becomes `Q`'s consumer, and the plan says it may consume `Q`.
///   One handler per queue.
/// - [`cron::Tick`](crate::cron::Tick): the Worker's schedule.
/// - [`tail::Events`](crate::tail::Events): what happened in the Workers that
///   name this one with [`Draft::tailed_by`].
#[diagnostic::on_unimplemented(
    message = "a Worker cannot be started with `{Self}`",
    label = "not an event a Worker handles",
    note = "an HTTP handler takes `worker::Request`, a queue consumer takes `queues::Batch<Q>`, a scheduled handler takes `cron::Tick`, and a consumer of other Workers' events takes `tail::Events`"
)]
pub trait Trigger: Sized + 'static {
    #[doc(hidden)]
    type Slot;
    #[doc(hidden)]
    type Out: 'static;

    #[doc(hidden)]
    fn attach<B: 'static>(worker: &mut Worker<B>, respond: Respond<B, Self, Self::Out>);
}

/// What a handler of the event `E` returns: [`spelter::Result`], as on
/// every host.
///
/// - HTTP: `spelter::Result<T>`, where `T` is a [`Response`] or text. An
///   error [answers 500 and is logged](https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker-macros/src/event.rs#L109-L150).
/// - Every other handler returns `spelter::Result<()>`. An error fails the run. For
///   a batch, unacknowledged messages are [retried up to the queue's limit](https://developers.cloudflare.com/queues/configuration/batching-retries/#delivery-failure).
#[diagnostic::on_unimplemented(
    message = "a handler of `{E}` cannot return `{Self}`",
    label = "not an answer to this event",
    note = "a handler returns `spelter::Result<T>`: an HTTP handler `spelter::Result<Response>`, and every other handler `spelter::Result<()>`"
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

/// A [`Draft`] that can still take a handler for `Slot`.
#[diagnostic::on_unimplemented(
    message = "this Worker already has a handler for `{Slot}`",
    label = "a second handler for the same kind of event",
    note = "a Worker has one handler per type of event, and one per queue; route inside that handler instead"
)]
pub trait Fill<Slot> {
    type Then;
    #[doc(hidden)]
    fn fill(self) -> Self::Then;
}

#[diagnostic::do_not_recommend]
impl<B, Q, S, T> Fill<slot::Fetch> for Draft<B, slot::Free, Q, S, T> {
    type Then = Draft<B, slot::Taken, Q, S, T>;
    fn fill(self) -> Self::Then {
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

#[diagnostic::do_not_recommend]
impl<B, Q, S, T> Fill<slot::Fetch> for Draft<B, slot::Answers, Q, S, T> {
    type Then = Draft<B, slot::Taken, Q, S, T>;
    fn fill(self) -> Self::Then {
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

#[diagnostic::do_not_recommend]
impl<B, F, Q, T> Fill<slot::Schedule> for Draft<B, F, Q, slot::Free, T> {
    type Then = Draft<B, F, Q, slot::Taken, T>;
    fn fill(self) -> Self::Then {
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

#[diagnostic::do_not_recommend]
impl<B, F, Q, S> Fill<slot::Tail> for Draft<B, F, Q, S, slot::Free> {
    type Then = Draft<B, F, Q, S, slot::Taken>;
    fn fill(self) -> Self::Then {
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

#[diagnostic::do_not_recommend]
impl<B, F, Q, S, T, Queue> Fill<slot::Batches<Queue>> for Draft<B, F, Q, S, T>
where
    Queue: Keyed,
    Q: Holds<Queue>,
    <Q as Holds<Queue>>::Out: NewQueue<Queue>,
{
    type Then = Draft<B, F, (Queue, Q), S, T>;
    fn fill(self) -> Self::Then {
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

/// Holds for a queue the Worker has no handler for yet.
pub trait NewQueue<Queue> {}

impl<Queue> NewQueue<Queue> for False {}

/// A set of handler kinds with at least one handler, which a Worker needs to be
/// declared.
#[diagnostic::on_unimplemented(
    message = "a Worker needs a handler",
    label = "this Worker has no handler",
    note = "attach one with `.handler(f)`, where `f` is an `async fn(&Deps, Request) -> spelter::Result<Response>` or another event, or answer the calls of an entrypoint with `.answers::<E>()`"
)]
pub trait Handled {}

impl<Q, S, T> Handled for (slot::Taken, Q, S, T) {}
impl<Q, S, T> Handled for (slot::Answers, Q, S, T) {}
impl<Queue, Rest, S, T> Handled for (slot::Free, (Queue, Rest), S, T) {}
impl<T> Handled for (slot::Free, (), slot::Taken, T) {}
impl Handled for (slot::Free, (), slot::Free, slot::Taken) {}

impl<B: 'static, F, Q, S, T> Draft<B, F, Q, S, T> {
    /// A plain `async fn` taking what the Worker is given and the event. The
    /// event chooses the trigger ([`Trigger`]) and what the handler may return
    /// ([`Answer`]).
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

    /// The Cloudflare [compatibility date](https://developers.cloudflare.com/workers/configuration/compatibility-dates/#setting-compatibility-date), which pins runtime behavior.
    pub fn compatibility_date(mut self, date: &str) -> Self {
        self.worker
            .declaration
            .set::<String>("compatibility_date", date.to_owned());
        self.worker.compatibility_date = date.to_owned();
        self
    }

    /// Turn on Cloudflare's [compatibility flags](https://developers.cloudflare.com/workers/configuration/compatibility-flags/)
    /// beyond what the date gives, such as `nodejs_compat`, in local Wrangler
    /// as on Cloudflare. A flag Cloudflare refuses fails the deploy by name. Call
    /// again for more.
    pub fn compatibility_flags<I: Into<String>>(
        mut self,
        flags: impl IntoIterator<Item = I>,
    ) -> Self {
        let all = &mut self.worker.compatibility_flags;
        for flag in flags.into_iter().map(Into::into) {
            if !all.contains(&flag) {
                all.push(flag);
            }
        }
        (self.worker.declaration).set::<Vec<String>>("compatibility_flags", all.clone());
        self
    }

    /// Hand each invocation of this Worker to the Worker `W` once it has
    /// ended, with its logs and exceptions; see [`tail`](crate::tail). `W`
    /// needs a handler that takes [`tail::Events`](crate::tail::Events). Call
    /// again for more than one consumer. The plan shows each.
    pub fn tailed_by<W: crate::tail::Watches>(mut self) -> Self {
        let consumer = W::consumer();
        if !self.worker.tails.iter().any(|known| known.is(&consumer)) {
            self.worker.tails.push(consumer);
        }
        self
    }

    /// In milliseconds, per invocation.
    pub fn cpu_ms(mut self, milliseconds: u32) -> Self {
        self.worker.declaration.set::<u32>("cpu_ms", milliseconds);
        self
    }

    /// Per invocation.
    pub fn subrequests(mut self, count: u32) -> Self {
        self.worker.declaration.set::<u32>("subrequests", count);
        self
    }

    /// Keep the Worker's log lines on Cloudflare, or not. Invocation logs
    /// stay off. Omit to keep [Cloudflare's default](https://developers.cloudflare.com/workers/observability/logs/workers-logs/#enable-workers-logs).
    pub fn logs(mut self, enabled: bool) -> Self {
        self.worker.declaration.set::<bool>("logs", enabled);
        self
    }

    /// Upload this directory of static assets with the Worker; see
    /// [`assets`](crate::assets). The plan shows its digest.
    pub fn assets(mut self, directory: impl Into<crate::assets::Directory>) -> Self {
        let directory = directory.into();
        #[cfg(not(spelter_function))]
        (self.worker.declaration)
            .set::<spelter::Artifact>("assets", crate::build::assets(directory.path));
        let handling = directory.handling;
        (self.worker.declaration)
            .set::<crate::assets::Handling>("asset_handling", handling.clone());
        self.worker.assets = Some(handling);
        self
    }

    /// Host the Durable Object class `C`: Cloudflare runs its objects in this
    /// Worker, with what the Worker is given. The plan shows the class; see
    /// [`durable`](crate::durable). A class with a
    /// [container](crate::durable::Object::CONTAINER) gets an application for
    /// it too, made after the Worker and gone before it.
    pub fn hosts<C: crate::durable::Object<Given = B>>(mut self) -> Self {
        let start = crate::durable::start::<C>();
        self.worker
            .handlers
            .classes
            .push((C::CLASS.to_owned(), start));
        let classes = self.worker.classes();
        self.worker
            .declaration
            .set::<Vec<String>>("classes", classes);
        #[cfg(not(spelter_function))]
        if !C::SCHEMA.is_empty() {
            let schemas = &mut self.worker.schemas;
            schemas.insert(C::CLASS.to_owned(), crate::durable::schema(C::SCHEMA));
            (self.worker.declaration).set::<Schemas>("schemas", schemas.clone());
        }
        #[cfg(not(spelter_function))]
        if !C::JOBS.is_empty() {
            let forms = C::JOBS.iter();
            let forms = forms.map(|(name, form)| ((*name).to_owned(), (*form).to_owned()));
            let jobs = &mut self.worker.jobs;
            jobs.insert(C::CLASS.to_owned(), forms.collect());
            (self.worker.declaration).set::<Forms>("jobs", jobs.clone());
        }
        if let Some(spec) = C::CONTAINER {
            let containers = &mut self.worker.containers;
            containers.push((C::CLASS, spec));
            let named = |(class, _): &(&str, _)| (*class).to_owned();
            let all: Vec<String> = containers.iter().map(named).collect();
            let online = containers.iter().filter(|(_, spec)| spec.internet);
            let online: Vec<String> = online.map(named).collect();
            let declaration = &mut self.worker.declaration;
            declaration.set::<Vec<String>>("containers", all);
            if !online.is_empty() {
                declaration.set::<Vec<String>>("online", online);
            }
        }
        self
    }

    /// When the Durable Objects this Worker hosts take new code while they are
    /// in use; see [`Updates`](crate::durable::Updates). It counts for each
    /// upload from the next on.
    pub fn object_updates(mut self, updates: crate::durable::Updates) -> Self {
        (self.worker.declaration).set::<crate::durable::Updates>("object_updates", updates);
        self.worker.object_updates = Some(updates);
        self
    }

    /// Run the workflow `W`: Spelter registers it with Cloudflare after each
    /// upload, and Cloudflare runs its instances in this Worker, with what the
    /// Worker is given. The plan shows the workflow; see
    /// [`workflows`](crate::workflows).
    pub fn runs<W: crate::workflows::Workflow<Given = B>>(mut self) -> Self {
        let run = crate::workflows::run::<W>();
        let workflows = &mut self.worker.handlers.workflows;
        workflows.push((W::NAME.to_owned(), run));
        let names: Vec<String> = workflows.iter().map(|(name, _)| name.clone()).collect();
        self.worker
            .declaration
            .set::<Vec<String>>("workflows", names);
        self
    }

    /// The class hosted last was this Worker's class `previous`. Cloudflare
    /// renames it, and its objects keep their storage.
    pub fn class_renamed_from(mut self, previous: &str) -> Self {
        let class = self.worker.handlers.classes.last().map(|(class, _)| class);
        let renamed = (class.cloned(), previous.to_owned());
        self.worker.renamed.push(renamed);
        let renamed: std::collections::BTreeMap<String, String> = (self.worker.renamed.iter())
            .filter_map(|(class, previous)| Some((class.clone()?, previous.clone())))
            .collect();
        (self.worker.declaration)
            .set::<std::collections::BTreeMap<String, String>>("renamed_classes", renamed);
        self
    }
}

/// The same options as [`spelter::ResourceExt`], while handlers are attached.
impl<B: Bindings<Worker>, F, Q, S, T> Draft<B, F, Q, S, T> {
    fn with(mut self, change: impl FnOnce(Worker<B>) -> Worker<B>) -> Self {
        self.worker = change(self.worker);
        self
    }

    /// The Worker's name within its scope.
    pub fn id(&self) -> &str {
        self.worker.declaration.id()
    }

    /// Select a configuration registered with `Stack::provide_as`.
    pub fn provider(self, name: impl Into<String>) -> Self {
        self.with(|worker| worker.provider(name))
    }

    /// Deploy through the local provider registered on the stack.
    pub fn local(self) -> Self {
        self.with(ResourceExt::local)
    }

    /// Use the normal provider, even in a local scope.
    pub fn remote(self) -> Self {
        self.with(ResourceExt::remote)
    }

    /// Claim state under a previous ID relative to the current scope. Its
    /// domains and queue consumers are renamed too.
    pub fn renamed_from(self, previous: impl Into<String>) -> Self {
        self.with(|worker| worker.renamed_from(previous))
    }

    /// Allow adoption of [queue consumers](https://developers.cloudflare.com/queues/configuration/configure-queues/)
    /// that deliver to a Worker Spelter did not make, or to none. A
    /// consumer that delivers to another Worker that Spelter made, for this
    /// stack or any other, is never adopted. The script still needs its
    /// ownership tag.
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

    pub fn protect_if(self, protect: bool) -> Self {
        self.with(|worker| worker.protect_if(protect))
    }

    /// Leave the Worker, its domains and consumers in place when they leave the
    /// stack.
    pub fn retain(self) -> Self {
        self.with(ResourceExt::retain)
    }

    pub fn retain_if(self, retain: bool) -> Self {
        self.with(|worker| worker.retain_if(retain))
    }

    /// Delete the Worker when it leaves the stack, whatever its scope says.
    pub fn destroy(self) -> Self {
        self.with(ResourceExt::destroy)
    }
}

impl<B: 'static, F: slot::Answering, Q, S, T> Draft<B, F, Q, S, T> {
    /// Answer the calls of the entrypoint `E`: the Worker exports it, and a
    /// Worker that binds it with [`Calls`] reaches its calls and nothing else
    /// of this Worker. A Worker that answers calls needs no other handler.
    /// See [`Entrypoint`].
    pub fn answers<E: Entrypoint<Given = B>>(mut self) -> Draft<B, F::Then, Q, S, T> {
        let entrypoints = &mut self.worker.handlers.entrypoints;
        entrypoints.push((E::NAME.to_owned(), rpc::answer::<E>()));
        let names: Vec<String> = entrypoints.iter().map(|(name, _)| name.clone()).collect();
        self.worker
            .declaration
            .set::<Vec<String>>("entrypoints", names);
        Draft {
            worker: self.worker,
            slots: PhantomData,
        }
    }
}

impl<B: 'static, Q, S, T> Draft<B, slot::Taken, Q, S, T> {
    /// Serve the Worker at its [`workers.dev` address](https://developers.cloudflare.com/workers/configuration/routing/workers-dev/#configure-workersdev).
    /// This requires an HTTP handler. Custom domains are configured separately.
    pub fn public(mut self) -> Self {
        self.worker.declaration.set::<bool>("public", true);
        self
    }

    /// Run the HTTP handler where [`Placement`] says, rather than near each
    /// request. It places nothing else: no queue, scheduled or call handler.
    pub fn placement(mut self, placement: Placement) -> Self {
        (self.worker.declaration).set::<Placement>("placement", placement.clone());
        self.worker.placement = Some(placement);
        self
    }

    /// Serve the Worker at this hostname, in a zone of the account: the
    /// apex of the zone or any name below it, such as `api.example.com`.
    /// Cloudflare manages the [DNS record and the certificate](https://developers.cloudflare.com/workers/configuration/routing/custom-domains/#background). The plan
    /// shows the domain as a resource of its own.
    pub fn domain(mut self, hostname: &str) -> Self {
        self.worker.domains.push(hostname.to_owned());
        self
    }
}

/// Where Cloudflare runs a Worker's HTTP handler, as [placement](https://developers.cloudflare.com/workers/configuration/placement/)
/// chooses. Without it, the handler runs near each request.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    /// Near what the handler reaches most, which Cloudflare learns from the
    /// Worker's traffic for up to 15 minutes after a deploy.
    Smart,
    /// In a cloud region: `aws:us-east-1`, `gcp:us-east4` or `azure:eastus`.
    Region(String),
    /// Near the server that answers HTTP at this hostname.
    Hostname(String),
    /// Near the server that answers TCP at this host and port, such as
    /// `db.example.com:5432`.
    Host(String),
}

impl Placement {
    #[cfg(not(spelter_function))]
    pub(crate) fn upload(&self) -> serde_json::Value {
        let (key, value) = match self {
            Placement::Smart => return serde_json::json!({"mode": "smart"}),
            Placement::Region(region) => ("region", region),
            Placement::Hostname(hostname) => ("hostname", hostname),
            Placement::Host(host) => ("host", host),
        };
        serde_json::json!({"mode": "targeted", key: value})
    }

    #[cfg(not(spelter_function))]
    fn refusal(&self) -> Option<String> {
        match self {
            Placement::Region(region)
                if !region.split_once(':').is_some_and(|(cloud, place)| {
                    ["aws", "gcp", "azure"].contains(&cloud) && !place.is_empty()
                }) =>
            {
                Some(format!(
                    "the placement region {region:?} needs a cloud and a region: write aws:us-east-1, gcp:us-east4 or azure:eastus"
                ))
            }
            Placement::Host(host)
                if !host
                    .rsplit_once(':')
                    .is_some_and(|(_, port)| port.parse::<u16>().is_ok()) =>
            {
                Some(format!(
                    "the placement host {host:?} needs a port: write db.example.com:5432"
                ))
            }
            _ => None,
        }
    }
}

#[spelter::attrs]
pub struct DomainAttrs {
    /// On Cloudflare, or a local stand-in's.
    pub id: String,
    /// `https://` and the hostname.
    pub url: String,
    /// `None` in local Wrangler.
    pub zone_id: Option<String>,
    /// `None` in local Wrangler.
    pub account_id: Option<String>,
    /// The script it routes to.
    pub worker: String,
}

/// A hostname that routes to a Worker. A Worker with [`Draft::domain`] declares
/// one beside itself. It is this stack's when it routes to a script carrying
/// the owner tag of its Worker.
#[spelter::resource("Cloudflare.Worker.Domain", attrs = DomainAttrs, provider = crate::Cloudflare)]
pub struct Domain {
    /// Changing it replaces the domain.
    #[prop(required, immutable)]
    pub hostname: String,
    /// The script the hostname routes to.
    #[prop(required)]
    pub worker: String,
    /// The owner tag of that script.
    #[prop(required)]
    pub owner: String,
}

impl<B: 'static, F, Q, T> Draft<B, F, Q, slot::Taken, T> {
    /// Run the scheduled handler on this cron schedule, [in UTC](https://developers.cloudflare.com/workers/configuration/cron-triggers/#background), such as
    /// `cron!("*/5 * * * *")`, which the [compiler reads](crate::cron::Cron). Call
    /// again for more than one schedule; the handler's [`Tick`] says which one fired.
    pub fn cron(mut self, schedule: impl InUtc) -> Self {
        self.worker.crons_push(schedule.text());
        self
    }
}

pub(crate) fn exports<R: spelter::Resource, S>(
    cx: &Scope,
    target: &spelter::Handle<R, S>,
    [prop, noun, verb]: [&'static str; 3],
    binding: &str,
    name: &'static str,
) {
    let binding = binding.to_owned();
    cx.require(target, prop, move |id, listed| {
        let listed = listed.and_then(|listed| listed.as_array());
        (!listed.is_some_and(|listed| listed.iter().any(|export| export == name))).then(|| {
            format!(
                "the binding {binding} reaches {noun} {name} of the Worker {id}, which does not {verb} it; {verb} it there with .{verb}s(), or bind the Worker that does"
            )
        })
    });
}

impl<B> Worker<B> {
    fn crons_push(&mut self, schedule: String) {
        self.crons.push(schedule);
        self.declaration
            .set::<Vec<String>>("crons", self.crons.clone());
    }
}

fn responder<B, E, O, C>(respond: C) -> C
where
    C: for<'a> Fn(&'a B, E) -> LocalBoxFuture<'a, spelter::Result<O>>,
{
    respond
}

impl<B, F, Q, S, T> spelter::Declare for Draft<B, F, Q, S, T>
where
    B: Bindings<Worker>,
    (F, Q, S, T): Handled,
{
    type Resource = Worker<B>;

    fn declare(self, _: &spelter::StackInfo) -> Worker<B> {
        self.worker
    }
}

impl<B, F, Q, S, T> From<Draft<B, F, Q, S, T>> for Worker<B>
where
    (F, Q, S, T): Handled,
{
    fn from(draft: Draft<B, F, Q, S, T>) -> Self {
        draft.worker
    }
}

impl<B> Worker<B> {
    fn classes(&self) -> Vec<String> {
        let classes = self.handlers.classes.iter();
        classes.map(|(class, _)| class.clone()).collect()
    }

    #[cfg(not(spelter_function))]
    fn workflows(&self) -> Vec<String> {
        let workflows = self.handlers.workflows.iter();
        workflows.map(|(name, _)| name.clone()).collect()
    }

    #[cfg(not(spelter_function))]
    fn entrypoints(&self) -> Vec<String> {
        let entrypoints = self.handlers.entrypoints.iter();
        entrypoints.map(|(name, _)| name.clone()).collect()
    }

    fn events(&self) -> Vec<String> {
        [
            ("fetch", self.handlers.fetch.is_some()),
            ("queue", !self.handlers.queues.is_empty()),
            ("scheduled", self.handlers.scheduled.is_some()),
            ("tail", self.handlers.tail.is_some()),
        ]
        .into_iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| name.to_owned())
        .collect()
    }
}

#[spelter::attrs]
pub struct WorkerAttrs {
    /// The script's name on Cloudflare or in local Wrangler.
    pub name: String,
    /// Its public address, if any.
    pub url: Option<String>,
    /// Of the module and settings deployed.
    pub digest: String,
    /// `spelter-owner-` and the Worker's instance: the tag that marks the
    /// script as this stack's.
    #[serde(default)]
    pub owner: String,
    /// The name a service binding calls it by. `None` without an HTTP handler.
    pub service: Option<String>,
    /// The version Cloudflare serves. `None` in local Wrangler.
    pub version: Option<String>,
    /// `None` in local Wrangler.
    pub account_id: Option<String>,
    /// The generated Wrangler configuration, in local development.
    pub config: Option<String>,
    /// Served at its `workers.dev` address.
    #[serde(default)]
    pub public: bool,
    /// The scripts that are handed its events. `None` without one, and in
    /// local Wrangler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailed_by: Option<Vec<String>>,
    /// In local development, the digest of the recorded AI calls it answers
    /// from, so editing them reloads it.
    pub fixtures: Option<String>,
}

/// The form of each job by its name, by class.
pub(crate) type Forms =
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

pub(crate) type Schemas = std::collections::BTreeMap<String, Vec<crate::durable::SchemaStep>>;

/// The props of a [`Worker`] as its provider reads them.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkerProps {
    /// The built module every Worker of the stack runs.
    pub module: spelter::Artifact,
    pub compatibility_date: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compatibility_flags: Vec<String>,
    /// The kinds of event it handles.
    #[serde(default)]
    pub events: Vec<String>,
    /// For the scheduled handler.
    #[serde(default)]
    pub crons: Vec<String>,
    /// Served at its `workers.dev` address.
    #[serde(default)]
    pub public: bool,
    pub logs: Option<bool>,
    pub cpu_ms: Option<u32>,
    pub subrequests: Option<u32>,
    /// The Durable Object classes it hosts.
    #[serde(default)]
    pub classes: Vec<String>,
    /// Each hosted class's earlier name, by current name.
    #[serde(default)]
    pub renamed_classes: std::collections::BTreeMap<String, String>,
    /// The steps of each hosted class's [`SCHEMA`](crate::durable::Object::SCHEMA).
    #[serde(default, skip_serializing_if = "Schemas::is_empty")]
    pub schemas: Schemas,
    /// The jobs of each hosted class.
    #[serde(default, skip_serializing_if = "Forms::is_empty")]
    pub jobs: Forms,
    /// When its Durable Objects in use take new code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_updates: Option<crate::durable::Updates>,
    /// The hosted classes with a container beside each object.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<String>,
    /// Those whose containers may reach the internet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub online: Vec<String>,
    /// The workflows it runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workflows: Vec<String>,
    /// The entrypoints whose calls it answers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entrypoints: Vec<String>,
    /// Its static assets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<spelter::Artifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_handling: Option<crate::assets::Handling>,
    /// Where Cloudflare runs its HTTP handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
}

pub(crate) const TYPE: &str = "Cloudflare.Worker";
pub(crate) const DELIVERY_FIELD: &str = "@trigger";
const HANDLER_FIELD: &str = "@handler";
const TAIL_FIELD: &str = "@tail";

impl<B: Bindings<Worker>> Worker<B> {
    fn bound(&self, cx: &Scope) -> spelter::Result<Given> {
        let given = || Given::of::<Worker, B>(cx);
        let (given, _beside) = crate::identity::asked_by(self.declaration.id(), given);
        #[cfg(not(spelter_function))]
        {
            *self.beside.lock().unwrap() = _beside;
        }
        given
    }
}

/// A type that `declare!` made for a [`Worker`], as a binding to another Worker
/// names it. What that Worker is given is checked where it is declared, and not
/// here, so two Workers can name each other.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a Worker",
    label = "names no Worker",
    note = "name the type `declare!` made for a Worker"
)]
pub trait DeclaredWorker: Declare + Default + 'static {
    #[doc(hidden)]
    fn resolve(cx: &Scope) -> spelter::Handle<Worker<()>, spelter::Unsettled>;
    #[doc(hidden)]
    fn tails(info: &spelter::StackInfo) -> Vec<crate::tail::Consumer>;
}

impl<W: Declare + Default + 'static> DeclaredWorker for W
where
    W::Resource: AnyWorker,
{
    fn resolve(cx: &Scope) -> spelter::Handle<Worker<()>, spelter::Unsettled> {
        cx.resolve::<W>().alike()
    }

    fn tails(info: &spelter::StackInfo) -> Vec<crate::tail::Consumer> {
        W::default().declare(info).tails()
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(message = "`{Self}` is not a Worker")]
pub trait AnyWorker {
    fn tails(self) -> Vec<crate::tail::Consumer>;
}

impl<B> AnyWorker for Worker<B> {
    fn tails(self) -> Vec<crate::tail::Consumer> {
        self.tails
    }
}

impl<B> Resource for Worker<B>
where
    B: Bindings<Worker>,
{
    const TYPE: &'static str = TYPE;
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

    fn given(&self, cx: &Scope) -> spelter::Result<Given> {
        #[cfg(not(spelter_function))]
        let (handler, calling) = crate::calls::calling(|| self.bound(cx));
        #[cfg(spelter_function)]
        let handler = self.bound(cx);
        let handler = handler?;
        #[cfg(not(spelter_function))]
        {
            let (date, flags) = (&self.compatibility_date, &self.compatibility_flags);
            if let Some(refusal) = crate::calls::too_early(&calling, date, flags) {
                return Err(spelter::Error::invalid(refusal));
            }
            let known = handler.known_allow();
            crate::binding::check_known(&known)?;
            if !self.beside.lock().unwrap().is_empty()
                && let Some(refusal) = crate::identity::too_early(date, flags)
            {
                return Err(spelter::Error::invalid(refusal));
            }
            let classes = self.classes();
            if let Some(refusal) = crate::durable::invalid(&classes, &self.renamed) {
                return Err(spelter::Error::invalid(refusal));
            }
            if let Some(refusal) = (self.object_updates).and_then(|u| u.refusal(&classes)) {
                return Err(spelter::Error::invalid(refusal));
            }
            if let Some(refusal) = self.assets.as_ref().and_then(|a| a.refusal()) {
                return Err(spelter::Error::invalid(refusal));
            }
            if let Some(refusal) = self.placement.as_ref().and_then(Placement::refusal) {
                return Err(spelter::Error::invalid(refusal));
            }
            if known.values().flatten().any(|s| s["type"] == "browser")
                && let Some(refusal) = crate::browser::too_early(&self.compatibility_date)
            {
                return Err(spelter::Error::invalid(refusal));
            }
            if self.assets.is_none()
                && let Some(files) = known.values().flatten().find(|s| s["type"] == "assets")
            {
                return Err(spelter::Error::invalid(format!(
                    "the binding {} fetches the Worker's static assets, and this Worker has none; give it a directory with .assets()",
                    files["name"].as_str().unwrap_or_default()
                )));
            }
            let workflows = self.workflows();
            let binds = known.values().flatten().any(|s| s["type"] == "workflow");
            let date = &self.compatibility_date;
            if let Some(refusal) = crate::workflows::invalid(&workflows, &classes, binds, date) {
                return Err(spelter::Error::invalid(refusal));
            }
            if let Some(refusal) = rpc::invalid(&self.entrypoints(), &classes, &workflows) {
                return Err(spelter::Error::invalid(refusal));
            }
            for statement in known.values().flatten() {
                let (field, exported, [noun, verb, module]) = match statement["type"].as_str() {
                    Some("durable_object_namespace") => (
                        "class_name",
                        &classes,
                        ["the Durable Object class", "host", "durable"],
                    ),
                    Some("workflow") => (
                        "workflow_name",
                        &workflows,
                        ["the workflow", "run", "workflows"],
                    ),
                    _ => continue,
                };
                let elsewhere = statement.get("script_name").is_some();
                if let Some(name) = statement[field]
                    .as_str()
                    .filter(|name| !elsewhere && !exported.iter().any(|e| e == name))
                {
                    return Err(spelter::Error::invalid(format!(
                        "the binding {} reaches {noun} {name}, which this Worker does not {verb}; {verb} it with .{verb}s(), or bind it with {module}::On<W> from the Worker that does",
                        statement["name"].as_str().unwrap_or_default()
                    )));
                }
            }
        }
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
        let tails = crate::tail::given(cx, self.declaration.id(), &self.tails)?;
        if deliveries.is_empty() && tails.is_empty() {
            return Ok(handler);
        }
        let handler = if handler.is_single() {
            handler.nest(HANDLER_FIELD)?
        } else {
            handler
        };
        let handler = handler.join(deliveries.nest(DELIVERY_FIELD)?)?;
        handler.join(tails.nest(TAIL_FIELD)?)
    }

    fn companions(&self, cx: &Scope, this: &Handle<Self>) {
        let id = this.id().rsplit('/').next().unwrap_or_default();
        #[cfg(not(spelter_function))]
        for declared in std::mem::take(&mut *self.beside.lock().unwrap()) {
            declared.declare(cx);
        }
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
        #[cfg(not(spelter_function))]
        for (class, spec) in &self.containers {
            let renamed = self.renamed.iter();
            let mut renamed = renamed.filter(|(now, _)| now.as_deref() == Some(*class));
            let previous = renamed.next().map(|(_, previous)| previous.as_str());
            cx.add(spec.application(id, (&this.name, &this.owner), class, previous));
        }
        if cx.is_runtime() {
            let _ = self
                .wiring
                .set(self.bound(cx).and_then(|given| given.plain_wiring()));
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
            tails: self.tails.clone(),
            renamed: self.renamed.clone(),
            containers: self.containers.clone(),
            compatibility_date: self.compatibility_date.clone(),
            compatibility_flags: self.compatibility_flags.clone(),
            placement: self.placement.clone(),
            #[cfg(not(spelter_function))]
            schemas: self.schemas.clone(),
            #[cfg(not(spelter_function))]
            jobs: self.jobs.clone(),
            object_updates: self.object_updates,
            assets: self.assets.clone(),
            wiring: self.wiring.clone(),
            #[cfg(not(spelter_function))]
            beside: self.beside.clone(),
        }
    }
}

impl<B, F, Q, S, T> Clone for Draft<B, F, Q, S, T> {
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
