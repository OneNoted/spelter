//! Durable Objects: classes whose objects Cloudflare runs one at a time,
//! each with [storage of its own](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/).
//!
//! A class is a Rust type that implements [`Object`], hosted by the Worker
//! that runs it with [`Draft::hosts`](crate::worker::Draft::hosts). It is
//! given what that Worker is given, since Cloudflare gives a class its
//! Worker's bindings. A Worker reaches a class only through an [`Objects`]
//! field: `Objects<C>` for a class it hosts, `Objects<C, On<W>>` for one
//! the Worker `W` hosts.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::durable::{self, Objects, State};
//! use spelter_cloudflare::worker::{Request, Response, Worker};
//!
//! declare! {
//!     pub Chat: Worker<ChatDeps> = Worker::new("Chat").handler(route).hosts::<Room>();
//! }
//!
//! #[derive(Bindings)]
//! pub struct ChatDeps {
//!     rooms: Objects<Room>,
//! }
//!
//! pub struct Room {
//!     state: State,
//! }
//!
//! impl durable::Object for Room {
//!     const CLASS: &'static str = "Room";
//!     const SCHEMA: &'static [&'static str] = &["CREATE TABLE said (line TEXT NOT NULL)"];
//!     type Given = ChatDeps;
//!
//!     async fn start(state: State, _: &ChatDeps) -> Result<Self> {
//!         Ok(Room { state })
//!     }
//!
//!     async fn fetch(&self, _: &ChatDeps, request: Request) -> Result<Response> {
//!         let line = request.path();
//!         let said = self.state.sql().execute("INSERT INTO said VALUES (?1)", &[line.into()])?;
//!         Ok(Response::ok(format!("{said} more")))
//!     }
//! }
//!
//! async fn route(deps: &ChatDeps, request: Request) -> Result<Response> {
//!     let room = deps.rooms.named(request.path())?;
//!     room.fetch(request).await
//! }
//! ```
//!
//! Every class is [SQLite-backed](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/#limits-and-constraints).
//! Removing a class deletes the storage of all its objects, so the plan
//! that does it says so and needs `.destroy()` on the Worker. A class
//! renamed with [`Draft::class_renamed_from`](crate::worker::Draft::class_renamed_from)
//! keeps its objects and their storage.

use std::future::Future;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

pub use crate::d1::Value;
pub use crate::sql::Statement;
pub use ::worker::WebSocketIncomingMessage as Message;
#[cfg(all(feature = "testing", not(spelter_function)))]
pub use client::Client;
#[cfg(all(feature = "testing", not(spelter_function)))]
pub(crate) use client::Opened;
pub use jobs::{Jobs, Stored};
pub use socket::{Close, Socket, State};
pub use spelter_cloudflare_macros::object;
pub use storage::{Alarm, Bookmark, Kv, List, Sql};

use wasm_bindgen::JsCast;

use crate::binding::{Allow, binding_name, binding_name_of};
use crate::calls::{Rpc, Wire, reply};
use crate::worker::{DeclaredWorker, Env, Request, Response, Target, Worker};

#[cfg(all(feature = "testing", not(spelter_function)))]
mod client;
mod jobs;
#[cfg(all(feature = "testing", not(spelter_function)))]
mod memory;
mod socket;
mod storage;

/// When objects in use take the code of an upload, as Cloudflare's
/// [code update strategy](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/).
/// Without one it is `Within` five minutes. Set it with
/// [`Draft::object_updates`](crate::worker::Draft::object_updates).
///
/// An object that takes new code starts again, and loses what it holds only in
/// memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "Strategy", into = "Strategy")]
pub enum Updates {
    /// Within seconds.
    AtOnce,
    /// When it has hibernated, or once this has passed since the upload: at
    /// most 24 hours. Cloudflare can end the wait earlier.
    Within(Duration),
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum Strategy {
    Immediate,
    Deferred { max_delay: serde_json::Number },
}

impl From<Strategy> for Updates {
    fn from(strategy: Strategy) -> Self {
        match strategy {
            Strategy::Immediate => Updates::AtOnce,
            Strategy::Deferred { max_delay } => {
                let seconds = max_delay.as_f64().unwrap_or_default();
                Updates::Within(Duration::try_from_secs_f64(seconds).unwrap_or_default())
            }
        }
    }
}

impl From<Updates> for Strategy {
    fn from(updates: Updates) -> Self {
        match updates {
            Updates::AtOnce => Strategy::Immediate,
            Updates::Within(longest) => Strategy::Deferred {
                max_delay: seconds(longest),
            },
        }
    }
}

fn seconds(time: Duration) -> serde_json::Number {
    match time.subsec_millis() {
        0 => time.as_secs().into(),
        millis => serde_json::Number::from_f64(time.as_secs() as f64 + f64::from(millis) / 1000.0)
            .unwrap_or_else(|| time.as_secs().into()),
    }
}

/// A Durable Object class in Rust: what one object keeps and how it answers.
/// Cloudflare makes an object on first use and runs one call of it at a time.
pub trait Object: Sized + 'static {
    /// The name Cloudflare knows the class by: a JavaScript identifier, unique
    /// in its Worker. Changing it is a rename; see
    /// [`Draft::class_renamed_from`](crate::worker::Draft::class_renamed_from).
    const CLASS: &'static str;
    /// The container that runs beside each object, if any.
    const CONTAINER: Option<crate::container::Spec> = None;
    /// SQL that makes the tables of each object, and changes them later. Each
    /// step runs once in the life of an object, in order, and is kept whole or
    /// not at all. A step can come from a file, with `include_str!`.
    ///
    /// They run before the first statement that [`State::sql`] is given, so an
    /// object that needs no table has none. **Only add steps.** One that changed
    /// after an object ran it is an error that names it. Steps an object ran
    /// and this program does not have, as after a rollback, are left alone.
    const SCHEMA: &'static [&'static str] = &[];
    /// Its Worker's capabilities.
    type Given: Bindings<Worker>;

    /// Nothing reaches the object until this returns.
    fn start(state: State, given: &Self::Given) -> impl Future<Output = spelter::Result<Self>>;

    /// Answer a request sent through a [`Stub`]. [`object`] writes one that
    /// refuses every request into a class with calls that has none.
    fn fetch(
        &self,
        given: &Self::Given,
        request: Request,
    ) -> impl Future<Output = spelter::Result<Response>>;

    /// Runs when the alarm set with [`State::set_alarm`] rings. One that fails
    /// rings again after two seconds, then later each time, and is given up
    /// after six more. An alarm that must not be lost sets itself again.
    fn alarm(
        &self,
        _given: &Self::Given,
        _alarm: Alarm,
    ) -> impl Future<Output = spelter::Result<()>> {
        async { Err(missing::<Self>("alarm")) }
    }

    /// A message on a WebSocket the object accepted with [`State::accept`].
    /// Without this, the first message closes the WebSocket with the code 1003
    /// and a reason that names the class. An error your handler
    /// returns is logged, and the WebSocket stays open.
    fn websocket_message(
        &self,
        _given: &Self::Given,
        socket: Socket,
        _message: Message,
    ) -> impl Future<Output = spelter::Result<()>> {
        async move {
            let reason = format!("the class {} takes no messages", Self::CLASS);
            socket.close(&Close::unsupported(reason))?;
            Err(missing::<Self>("WebSocket message"))
        }
    }

    /// A WebSocket ended: the client closed it, is gone, or broke the
    /// protocol. A close is already answered, so nothing can be sent to it,
    /// and [`State::sockets`] leaves it out. It does not run when Cloudflare
    /// starts a busy object again [for a deploy](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/).
    fn websocket_close(
        &self,
        _given: &Self::Given,
        _socket: Socket,
        _close: Close,
    ) -> impl Future<Output = spelter::Result<()>> {
        async { Ok(()) }
    }

    #[doc(hidden)]
    const CALLS: &'static [&'static str] = &[];

    /// Each job's name and form.
    #[doc(hidden)]
    const JOBS: &'static [(&'static str, &'static str)] = &[];

    #[doc(hidden)]
    fn __job<'a>(
        &'a self,
        _given: &'a Self::Given,
        _name: &'a str,
        _arguments: &'a str,
    ) -> impl Future<Output = __private::Outcome> + 'a {
        async { __private::Outcome::Unknown }
    }

    #[doc(hidden)]
    fn __call<'a>(
        &'a self,
        _given: &'a Self::Given,
        _name: &'a str,
        _arguments: &'a str,
    ) -> impl Future<Output = __private::Outcome> + 'a {
        async { __private::Outcome::Unknown }
    }
}

fn begins(step: &str) -> &str {
    step.trim_start().lines().next().unwrap_or_default()
}

fn step(index: usize, begins: &str) -> String {
    let quoted = match begins {
        "" => String::new(),
        begins => format!(", {begins:?}"),
    };
    format!("step {} of the schema{quoted}", index + 1)
}

/// A step of a class's [`SCHEMA`](Object::SCHEMA), as the Worker declares it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SchemaStep {
    /// Its first line.
    pub begins: String,
    pub digest: String,
}

fn missing<C: Object>(handler: &str) -> spelter::Error {
    spelter::Error::msg(format!("the class {} has no {handler} handler", C::CLASS))
}

/// The Worker that binds the class hosts it.
pub struct Here;

/// The Worker `W` hosts the class.
pub struct On<W>(PhantomData<fn() -> W>);

/// The objects of the class `C`, and no other.
///
/// `Objects<C>` binds a class this Worker hosts under the class's name:
/// `Objects<Room>` is `ROOM`. `Objects<C, On<W>>` binds one `W` hosts under
/// both names: `CHAT_ROOM`.
///
/// With the `testing` feature, [`Objects::answering`] hands each request to a
/// function, and [`Objects::running`] runs the class's own code, with its
/// storage in memory, for a native test.
pub struct Objects<C, H = Here> {
    namespace: Lookup,
    class: PhantomData<fn() -> (C, H)>,
}

#[derive(Clone)]
enum Lookup {
    Live(::worker::ObjectNamespace, Option<String>),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Testing {
        made: Rc<std::cell::Cell<u64>>,
        object: Rc<dyn Fn(String) -> (Target, Wire)>,
    },
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Running(Rc<memory::World>),
}

#[derive(Clone, Copy)]
enum Asked<'a> {
    Named(&'a str),
    New,
    WithId(&'a str),
}

impl<C, H> Clone for Objects<C, H> {
    fn clone(&self) -> Self {
        Objects {
            namespace: self.namespace.clone(),
            class: PhantomData,
        }
    }
}

fn subject<C: Object>() -> String {
    format!("the Durable Object class {}", C::CLASS)
}

fn calls<C: Object>(binding: &str) {
    if !C::CALLS.is_empty() {
        crate::calls::record(binding, subject::<C>);
    }
}

fn reach(name: &str, class: &str) -> Grant<Worker, String> {
    Grant::new("Cloudflare.DurableObject.Objects", name.to_owned()).allow(Allow::binding(
        name,
        "durable_object_namespace",
        [("class_name", Input::from(class.to_owned()).erase())],
    ))
}

async fn namespace<C, H>(name: String, env: &Env) -> spelter::Result<Objects<C, H>> {
    let namespace = env.durable_object(&name).map_err(|error| {
        spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
    })?;
    let build = env.var(crate::binding::BUILD_VAR).ok();
    Ok(Objects {
        namespace: Lookup::Live(namespace, build.map(|build| build.to_string())),
        class: PhantomData,
    })
}

impl<C: Object> Bindings<Worker> for Objects<C> {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        calls::<C>(&binding_name(C::CLASS));
        Ok(reach(&binding_name(C::CLASS), C::CLASS))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        namespace(name, env).await
    }
}

impl<C, W> Bindings<Worker> for Objects<C, On<W>>
where
    C: Object,
    W: DeclaredWorker,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = format!("{}_{}", binding_name_of::<W>(), binding_name(C::CLASS));
        calls::<C>(&name);
        let target = W::resolve(cx);
        let words = ["classes", "the Durable Object class", "host"];
        crate::worker::exports(cx, &target, words, &name, C::CLASS);
        let grant = Grant::new("Cloudflare.DurableObject.Objects", name.clone());
        Ok(grant
            .may("reach the objects of", &target)
            .allow(Allow::binding(
                &name,
                "durable_object_namespace",
                [
                    ("class_name", Input::from(C::CLASS.to_owned()).erase()),
                    ("script_name", Input::from(&target.name).erase()),
                ],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        namespace(name, env).await
    }
}

impl<C, H> Objects<C, H> {
    /// Objects that answer each request with `answer`, given the object's
    /// ID, for a native test. A named object's ID is its name, and a
    /// unique one's is new. An error `answer` returns reaches the caller,
    /// as an [exception a class throws](https://developers.cloudflare.com/durable-objects/best-practices/error-handling/) does.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering<F, Fut>(answer: F) -> Self
    where
        F: Fn(String, Request) -> Fut + 'static,
        Fut: Future<Output = spelter::Result<Response>> + 'static,
    {
        let answer = Arc::new(answer);
        Self::testing(move |id| {
            let answer = answer.clone();
            let target = Target::Answering(Arc::new(move |request| {
                Box::pin(answer(id.clone(), request))
            }));
            let calls = Wire::Answering(Arc::new(|_, _| {
                Box::pin(async {
                    Err(spelter::Error::invalid(
                        "objects from Objects::answering answer only requests: make them with Objects::running to answer calls",
                    ))
                })
            }));
            (target, calls)
        })
    }

    #[cfg(all(feature = "testing", not(spelter_function)))]
    fn testing(object: impl Fn(String) -> (Target, Wire) + 'static) -> Self {
        Objects {
            namespace: Lookup::Testing {
                made: Rc::default(),
                object: Rc::new(object),
            },
            class: PhantomData,
        }
    }

    /// The same object wherever it is asked for, made on first use.
    pub fn named(&self, name: &str) -> spelter::Result<Stub<C>> {
        self.stub(Asked::Named(name))
    }

    /// A new object with an ID no other has.
    pub fn unique(&self) -> spelter::Result<Stub<C>> {
        self.stub(Asked::New)
    }

    /// The object with an ID from [`Stub::id`].
    pub fn with_id(&self, id: &str) -> spelter::Result<Stub<C>> {
        self.stub(Asked::WithId(id))
    }

    fn stub(&self, asked: Asked<'_>) -> spelter::Result<Stub<C>> {
        match &self.namespace {
            Lookup::Live(namespace, build) => {
                let id = match asked {
                    Asked::Named(name) => namespace.id_from_name(name),
                    Asked::New => namespace.unique_id(),
                    Asked::WithId(id) => namespace.id_from_string(id),
                };
                let id = id.map_err(crate::refusal::worker)?;
                let stub = id.get_stub().map_err(crate::refusal::worker)?;
                let calls = stub.into_rpc::<Rpc>();
                let fetcher = calls
                    .clone()
                    .unchecked_into::<::worker::worker_sys::Fetcher>();
                Ok(Stub {
                    id: id.to_string(),
                    target: Target::Live(::worker::Fetcher::from(fetcher)),
                    calls: Wire::Live(calls, build.clone()),
                    class: PhantomData,
                })
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Lookup::Running(world) => {
                let (id, target, calls) = world.reach(asked)?;
                Ok(Stub {
                    id,
                    target,
                    calls,
                    class: PhantomData,
                })
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Lookup::Testing { made, object } => {
                let id = match asked {
                    Asked::Named(id) | Asked::WithId(id) => id.to_owned(),
                    Asked::New => {
                        made.set(made.get() + 1);
                        format!("{:064x}", made.get())
                    }
                };
                let (target, calls) = object(id.clone());
                Ok(Stub {
                    id,
                    target,
                    calls,
                    class: PhantomData,
                })
            }
        }
    }
}

impl<C: Object, H> Objects<C, H> {
    /// Objects each made with `make` from its ID on first use and kept, for a
    /// class with a stand-in for what [`Objects::running`] does not have. A
    /// call goes through the same encoding as on Cloudflare.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn serving(given: C::Given, make: impl Fn(&str) -> C + 'static) -> Self {
        let given = Rc::new(given);
        let objects = std::cell::RefCell::new(std::collections::HashMap::new());
        Self::testing(move |id| {
            let mut objects = objects.borrow_mut();
            let object = objects.entry(id.clone()).or_insert_with(|| {
                let object = make(&id);
                let given = given.clone();
                Rc::new(Live::<C> {
                    given,
                    object,
                    build: None,
                    state: None,
                }) as Rc<dyn Running>
            });
            let (fetching, calling) = (object.clone(), object.clone());
            let target = Target::Answering(Arc::new(move |request| {
                let object = fetching.clone();
                Box::pin(async move { object.fetch(request).await })
            }));
            let calls = Wire::Answering(Arc::new(move |name, arguments| {
                let object = calling.clone();
                Box::pin(async move { Ok(object.call(name.to_owned(), arguments, None).await) })
            }));
            (target, calls)
        })
    }
}

#[cfg(all(feature = "testing", not(spelter_function)))]
impl<C: Object, H> Objects<C, H> {
    /// Objects that run the class's own code in a native test, from
    /// [`Object::start`] on, with a [`State`] that keeps everything in memory:
    /// [SQL](State::sql) with the class's [`SCHEMA`](Object::SCHEMA),
    /// [keys](State::kv), transactions and the alarm.
    ///
    /// Time stands still, for all of them, until [`Objects::advance`], and only
    /// that rings an alarm. What [`State::wait_until`] goes on with is over
    /// before the caller has its answer. [`Response::client`] is the client of a
    /// WebSocket. Containers need local Wrangler.
    pub fn running(given: C::Given) -> Self {
        Self::running_with(|_| given)
    }

    /// [`Objects::running`] for a Worker that binds the class it hosts: `given`
    /// gets that binding, which reaches the same objects.
    pub fn running_with(given: impl FnOnce(Objects<C>) -> C::Given) -> Self {
        let container = crate::container::Declared::of::<C>(None);
        let world = Rc::new(memory::World::new(C::CLASS, container, kept::<C>()));
        let given = Rc::new(given(Objects::of(world.clone())));
        world.begin(Box::new(move |state| {
            Box::pin(begin::<C>(state, given.clone(), None))
        }));
        Objects::of(world)
    }

    fn of(world: Rc<memory::World>) -> Self {
        Objects {
            namespace: Lookup::Running(world),
            class: PhantomData,
        }
    }

    fn world(&self) -> spelter::Result<&memory::World> {
        match &self.namespace {
            Lookup::Running(world) => Ok(world),
            _ => Err(spelter::Error::invalid(
                "only objects from Objects::running can be restarted, and have a clock",
            )),
        }
    }

    /// Let an object from [`Objects::running`] sleep, as Cloudflare does when nobody
    /// says anything for a while. What it held in its fields is gone, and its
    /// WebSockets stay, with their tags and attachments. Its next event starts it
    /// again. An error while an event of it is not over.
    pub fn hibernate(&self, object: &Stub<C>) -> spelter::Result<()> {
        self.world()?.hibernate(&object.id)
    }

    /// Stop an object from [`Objects::running`], as a deploy or a crash does.
    /// Its next event starts it again, with what its storage holds and without
    /// what it held in memory. Its WebSockets are cut off, and
    /// [`Object::websocket_close`] does not run for them.
    pub fn restart(&self, object: &Stub<C>) -> spelter::Result<()> {
        self.world()?.restart(&object.id);
        Ok(())
    }

    /// Let `time` pass for all objects from [`Objects::running`], and ring each
    /// alarm that is due by then, in order. One that fails rings again after 2,
    /// 4, 8, 16, 32 and 64 seconds [as on Cloudflare](https://developers.cloudflare.com/durable-objects/api/alarms/),
    /// if they pass too. One whose last ring failed is the error.
    pub async fn advance(&self, time: Duration) -> spelter::Result<()> {
        self.world()?.advance(time).await
    }
}

/// One object of the class `C`. The calls of a class marked with
/// [`object`] are methods of its stub.
pub struct Stub<C> {
    id: String,
    target: Target,
    calls: Wire,
    class: PhantomData<fn() -> C>,
}

#[doc(hidden)]
pub mod __private {
    pub use super::jobs::Job;
    pub use crate::calls::{Outcome, answer, arguments};
    pub use crate::worker::{Request, Response};
    pub use spelter::Result;
    pub use std::future::Future;
    pub use std::time::{Duration, SystemTime};

    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use super::{Object, Stub};

    pub fn no_fetch(class: &str) -> spelter::Error {
        spelter::Error::msg(format!(
            "the class {class} answers only calls, not requests"
        ))
    }

    pub fn call<'a, C: Object, A: Serialize, T: DeserializeOwned>(
        stub: &'a Stub<C>,
        name: &'static str,
        shape: &'static str,
        arguments: A,
    ) -> impl Future<Output = Result<T>> + use<'a, C, A, T> {
        crate::calls::send(&stub.calls, super::subject::<C>(), (name, shape), arguments)
    }
}

impl<C> Stub<C> {
    /// For [`Objects::with_id`].
    pub fn id(&self) -> &str {
        &self.id
    }

    /// A request naming only a path goes to that path at
    /// [`SERVICE_ORIGIN`](crate::worker::SERVICE_ORIGIN).
    pub async fn fetch(&self, request: Request) -> spelter::Result<Response> {
        self.target.fetch(request).await
    }
}

#[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
pub(crate) trait Running {
    fn fetch(&self, request: Request) -> LocalBoxFuture<'_, spelter::Result<Response>>;
    fn alarm(&self, alarm: Alarm) -> LocalBoxFuture<'_, spelter::Result<()>>;
    fn message(&self, socket: Socket, message: Message) -> LocalBoxFuture<'_, spelter::Result<()>>;
    fn close(&self, socket: Socket, close: Close) -> LocalBoxFuture<'_, spelter::Result<()>>;
    fn call(
        &self,
        name: String,
        arguments: String,
        build: Option<String>,
    ) -> LocalBoxFuture<'_, String>;
}

#[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
struct Live<C: Object> {
    given: Rc<C::Given>,
    object: C,
    build: Option<String>,
    state: Option<State>,
}

impl<C: Object> Running for Live<C> {
    fn fetch(&self, request: Request) -> LocalBoxFuture<'_, spelter::Result<Response>> {
        Box::pin(self.object.fetch(&self.given, request))
    }
    fn alarm(&self, alarm: Alarm) -> LocalBoxFuture<'_, spelter::Result<()>> {
        Box::pin(async move {
            match &self.state {
                Some(state) if state.keeps_jobs()? => {
                    state.run_jobs(&self.object, &self.given, alarm).await
                }
                _ => self.object.alarm(&self.given, alarm).await,
            }
        })
    }
    fn message(&self, socket: Socket, message: Message) -> LocalBoxFuture<'_, spelter::Result<()>> {
        Box::pin(self.object.websocket_message(&self.given, socket, message))
    }
    fn close(&self, socket: Socket, close: Close) -> LocalBoxFuture<'_, spelter::Result<()>> {
        Box::pin(self.object.websocket_close(&self.given, socket, close))
    }
    fn call(
        &self,
        name: String,
        arguments: String,
        build: Option<String>,
    ) -> LocalBoxFuture<'_, String> {
        Box::pin(async move {
            let outcome = self.object.__call(&self.given, &name, &arguments).await;
            let builds = (self.build.as_deref(), build.as_deref());
            reply(&subject::<C>(), &name, builds, outcome)
        })
    }
}

/// The state Cloudflare hands an object, and the variable that lists the
/// classes whose containers may reach the internet.
pub(crate) type Handed = (::worker::worker_sys::DurableObjectState, Option<String>);

pub(crate) type Start<B> = Arc<
    dyn Fn(
            Rc<B>,
            Handed,
            Option<String>,
        ) -> LocalBoxFuture<'static, spelter::Result<Rc<dyn Running>>>
        + Send
        + Sync,
>;

/// The steps of its schema, and whether it has jobs.
type Keeps = (&'static [&'static str], bool);

fn kept<C: Object>() -> Keeps {
    (C::SCHEMA, !C::JOBS.is_empty())
}

async fn begin<C: Object>(
    state: State,
    given: Rc<C::Given>,
    build: Option<String>,
) -> spelter::Result<Rc<dyn Running>> {
    state.adopt_alarm().await?;
    let object = C::start(state.clone(), &given).await?;
    Ok(Rc::new(Live::<C> {
        given,
        object,
        build,
        state: Some(state),
    }))
}

pub(crate) fn start<C: Object>() -> Start<C::Given> {
    Arc::new(
        |given: Rc<C::Given>, (raw, online): Handed, build: Option<String>| {
            let container = crate::container::Declared::of::<C>(online.as_deref());
            let state = State::new(raw, container, kept::<C>());
            Box::pin(begin::<C>(state, given, build))
        },
    )
}

#[cfg(not(spelter_function))]
pub(crate) use deploy::*;

#[cfg(not(spelter_function))]
mod deploy {
    use std::collections::BTreeMap;

    use serde_json::{Map, Value, json};
    use spelter::Unseen;

    use super::{Duration, SchemaStep, Updates};
    use crate::worker::{Schemas, WorkerProps};

    /// The module a Worker that hosts classes is uploaded with: the built
    /// module, and each class as a [named export](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/#omitting-a-class-from-exports).
    pub(crate) const MAIN: &str = "spelter.mjs";

    pub(crate) fn exports_classes(props: &WorkerProps) -> bool {
        !props.classes.is_empty() || !props.workflows.is_empty() || !props.entrypoints.is_empty()
    }

    pub(crate) fn main_module(module: &str, props: &WorkerProps) -> String {
        let module = serde_json::to_string(module).unwrap_or_default();
        let all = format!("export * from {module};\nexport {{ default }} from {module};\n");
        all + &class_exports(&module, props)
    }

    pub(crate) fn class_exports(module: &str, props: &WorkerProps) -> String {
        let mut source = String::new();
        if !props.classes.is_empty() {
            source.push_str(&format!("import {{ durable }} from {module};\n"));
        }
        for class in &props.classes {
            source.push_str(&format!("export const {class} = durable({class:?});\n"));
        }
        if !props.workflows.is_empty() {
            source.push_str(&format!(
                "import {{ WorkflowEntrypoint }} from \"cloudflare:workers\";\nimport {{ NonRetryableError }} from \"cloudflare:workflows\";\nimport {{ workflow }} from {module};\n"
            ));
        }
        for workflow in &props.workflows {
            source.push_str(&format!(
                "export const {workflow} = workflow({workflow:?}, WorkflowEntrypoint, NonRetryableError);\n"
            ));
        }
        if !props.entrypoints.is_empty() {
            source.push_str(&format!("import {{ entrypoint }} from {module};\n"));
        }
        for entrypoint in &props.entrypoints {
            source.push_str(&format!(
                "export const {entrypoint} = entrypoint({entrypoint:?});\n"
            ));
        }
        source
    }

    // A module cannot bind these words as names.
    // https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Lexical_grammar#reserved_words
    const RESERVED: &str = "break case catch class const continue debugger default delete do else \
        export extends false finally for function if import in instanceof new null return super \
        switch this throw true try typeof var void while with let static yield await enum \
        implements interface package private protected public arguments eval";

    const BOUND: [&str; 4] = [
        "durable",
        "workflow",
        "WorkflowEntrypoint",
        "NonRetryableError",
    ];

    pub(crate) fn unexportable(kind: &str, name: &str) -> Option<String> {
        if !is_identifier(name) {
            return Some(format!(
                "the {kind} {name:?} needs a JavaScript identifier for a name: letters, digits, '_' or '$', not starting with a digit"
            ));
        }
        (RESERVED.split_whitespace().any(|word| word == name) || BOUND.contains(&name)).then(|| {
            format!("the {kind} {name} needs another name, since JavaScript or the Worker's module already uses {name}")
        })
    }

    fn is_identifier(name: &str) -> bool {
        name.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    }

    pub(crate) fn invalid(
        classes: &[String],
        renamed: &[(Option<String>, String)],
    ) -> Option<String> {
        for (index, class) in classes.iter().enumerate() {
            if let Some(refusal) = unexportable("Durable Object class", class) {
                return Some(refusal);
            }
            if classes[..index].contains(class) {
                return Some(format!(
                    "the Worker hosts two Durable Object classes named {class}"
                ));
            }
        }
        for (index, (class, previous)) in renamed.iter().enumerate() {
            let Some(class) = class else {
                return Some(format!(
                    "class_renamed_from({previous:?}) follows the .hosts() of the class that was {previous}"
                ));
            };
            for (other, before) in &renamed[..index] {
                let other = other.as_deref().unwrap_or_default();
                if other == class {
                    return Some(format!(
                        "the Durable Object class {class} is renamed from both {before} and {previous}, and a class keeps the objects of one: keep one .class_renamed_from() after its .hosts()"
                    ));
                }
                if before == previous {
                    return Some(format!(
                        "the Durable Object classes {other} and {class} are both renamed from {previous}, and only one can keep its objects: keep .class_renamed_from({previous:?}) on one of them"
                    ));
                }
            }
            if previous.contains('/') {
                return Some(format!(
                    "moving a Durable Object class between Workers is not supported yet: {class} cannot take the objects of {previous}; keep the class on the Worker that hosts it"
                ));
            }
            if !is_identifier(previous) || previous == class || classes.contains(previous) {
                return Some(format!(
                    "the Durable Object class {class} cannot be renamed from {previous:?}: name a class this Worker hosted before, under another name"
                ));
            }
        }
        None
    }

    pub(crate) fn occupied(props: &WorkerProps, prior: Option<&WorkerProps>) -> Option<String> {
        let had: &[String] = prior.map_or(&[], |prior| &prior.classes);
        let (class, previous) = (props.renamed_classes.iter())
            .find(|(class, previous)| had.contains(class) && had.contains(previous))?;
        Some(format!(
            "the Durable Object class {class} cannot take the objects of {previous}, since this Worker already has a class {class} with objects of its own: rename {previous} to a class the Worker does not have, or drop .class_renamed_from({previous:?}) to delete {previous}"
        ))
    }

    /// The [declarative exports](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/#the-declarative-exports-field)
    /// of a Worker that hosts `props`'s classes and hosted `prior`'s: a
    /// live entry for each class, and for a class it hosted before and no
    /// longer does, a rename or a deletion.
    pub(crate) fn exports(props: &WorkerProps, prior: Option<&WorkerProps>) -> Option<Value> {
        let had: &[String] = prior.map_or(&[], |prior| &prior.classes);
        let mut exports = Map::new();
        for class in &props.classes {
            exports.insert(
                class.clone(),
                json!({"type": "durable-object", "storage": "sqlite"}),
            );
        }
        for (class, previous) in &props.renamed_classes {
            if had.contains(previous) {
                exports.insert(
                    previous.clone(),
                    json!({"type": "durable-object", "state": "renamed", "renamed_to": class}),
                );
            }
        }
        for class in had {
            if !exports.contains_key(class) {
                exports.insert(
                    class.clone(),
                    json!({"type": "durable-object", "state": "deleted"}),
                );
            }
        }
        (!exports.is_empty()).then_some(Value::Object(exports))
    }

    pub(crate) fn schema(steps: &[&'static str]) -> Vec<SchemaStep> {
        let step = |step: &&str| {
            let text = step.replace("\r\n", "\n");
            SchemaStep {
                begins: super::begins(&text).to_owned(),
                digest: spelter::Artifact::content_digest(text),
            }
        };
        steps.iter().map(step).collect()
    }

    /// The steps of each class that `had` knows, by the name it has now: what
    /// they were, and what they are.
    fn schemas<'a>(
        props: &'a WorkerProps,
        had: &'a Schemas,
    ) -> impl Iterator<Item = (&'a String, &'a [SchemaStep], &'a [SchemaStep])> {
        (props.classes.iter()).filter_map(|class| {
            let renamed = || had.get(props.renamed_classes.get(class)?);
            let now = props.schemas.get(class).map_or(&[][..], Vec::as_slice);
            Some((class, had.get(class).or_else(renamed)?.as_slice(), now))
        })
    }

    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(untagged)]
    enum Steps {
        Named(Vec<(String, String)>),
        Digests(String),
    }

    const SHORTEST: usize = 8;

    /// The steps objects can have run once `props` is live, where those before
    /// ran `had`.
    pub(crate) fn most(props: &WorkerProps, had: &Schemas) -> Schemas {
        let mut most = props.schemas.clone();
        for (class, before, now) in schemas(props, had) {
            if before.len() > now.len() {
                most.insert(class.clone(), before.to_vec());
            }
        }
        most
    }

    pub(crate) fn written(schemas: &Schemas) -> Option<String> {
        let text = |write: fn(&[SchemaStep]) -> Steps| {
            let written: BTreeMap<_, _> = (schemas.iter())
                .map(|(class, steps)| (class, write(steps)))
                .collect();
            json!(written).to_string()
        };
        let named = text(|steps| {
            let short = |text: &str, longest| text.chars().take(longest).collect();
            let named = |step: &SchemaStep| (short(&step.digest, 16), short(&step.begins, 60));
            Steps::Named(steps.iter().map(named).collect())
        });
        // https://developers.cloudflare.com/workers/platform/limits/#environment-variables
        let fits = named.len() <= 5000;
        (!schemas.is_empty()).then(|| match fits {
            true => named,
            false => text(|steps| {
                Steps::Digests(steps.iter().map(|step| &step.digest[..SHORTEST]).collect())
            }),
        })
    }

    pub(crate) fn read(text: &str) -> Option<Schemas> {
        let written: BTreeMap<String, Steps> = serde_json::from_str(text).ok()?;
        let step = |(digest, begins)| SchemaStep { begins, digest };
        let steps = |steps| match steps {
            Steps::Named(steps) => steps.into_iter().map(step).collect(),
            Steps::Digests(all) => (all.as_bytes().chunks(SHORTEST))
                .map(|digest| step((String::from_utf8_lossy(digest).into_owned(), String::new())))
                .collect(),
        };
        Some(
            (written.into_iter())
                .map(|(class, all)| (class, steps(all)))
                .collect(),
        )
    }

    /// Why objects that ran the steps of an earlier upload would refuse these.
    pub(crate) fn edited(props: &WorkerProps, had: &Schemas) -> Option<spelter::Error> {
        schemas(props, had).find_map(|(class, before, now)| {
            let mut steps = before.iter().zip(now).enumerate();
            let (index, (ran, _)) =
                steps.find(|(_, (ran, now))| !now.digest.starts_with(&ran.digest))?;
            let step = super::step(index, &ran.begins);
            let step = format!("the Durable Object class {class}: {step},");
            Some(crate::refusal::changed(&step, "its objects", "step"))
        })
    }

    pub(crate) fn notes(props: &WorkerProps, prior: Option<&WorkerProps>) -> Vec<String> {
        let had: &[String] = prior.map_or(&[], |prior| &prior.classes);
        let renamed: BTreeMap<&String, &String> = (props.renamed_classes.iter())
            .filter(|(_, previous)| had.contains(previous))
            .collect();
        let mut notes = Vec::new();
        for class in props.classes.iter().filter(|class| !had.contains(class)) {
            notes.push(match renamed.get(class) {
                Some(previous) => format!(
                    "renames the Durable Object class {previous} to {class}; its objects and their storage stay"
                ),
                None => format!("makes the Durable Object class {class}, stored in SQLite"),
            });
        }
        for class in removed(props, prior) {
            notes.push(format!(
                "deletes the Durable Object class {class} and the storage of all its objects"
            ));
        }
        let last = prior.map(|prior| schemas(props, &prior.schemas));
        for (class, before, now) in last.into_iter().flatten() {
            for (index, gone) in before.iter().enumerate().skip(now.len()) {
                notes.push(format!(
                    "the Durable Object class {class} no longer has {}; objects that ran it keep what it did. Put it back before you add another",
                    super::step(index, &gone.begins)
                ));
            }
        }
        notes.extend(prior.into_iter().flat_map(|prior| lost_jobs(props, prior)));
        notes
    }

    /// The jobs an object can still keep, and this program runs no longer.
    fn lost_jobs(props: &WorkerProps, prior: &WorkerProps) -> Vec<String> {
        let mut lost = Vec::new();
        for class in &props.classes {
            let renamed = || prior.jobs.get(props.renamed_classes.get(class)?);
            let had = prior.jobs.get(class).or_else(renamed);
            let now = |job: &String| props.jobs.get(class)?.get(job);
            for (job, form) in had.into_iter().flatten() {
                let (what, back) = match now(job) {
                    Some(now) if now == form => continue,
                    Some(now) => (format!("is now `{now}` and was `{form}`"), "as it was"),
                    None => (format!("is gone, `{form}`"), "back"),
                };
                lost.push(format!(
                    "the job {job} of the Durable Object class {class} {what}: those stored fail and are kept until it is {back}, or they are cancelled"
                ));
            }
        }
        lost
    }

    impl Updates {
        pub(crate) fn refusal(&self, classes: &[String]) -> Option<String> {
            if classes.is_empty() {
                return Some(".object_updates() is for the Durable Objects of a Worker, and this Worker hosts no class: host one with .hosts(), or drop it".to_owned());
            }
            match self {
                Updates::Within(longest) if *longest > Duration::from_secs(86_400) => {
                    Some(format!(
                        "Cloudflare holds a code update of a Durable Object back for at most 24 hours, and .object_updates() asks for {}",
                        spoken(*longest)
                    ))
                }
                _ => None,
            }
        }
    }

    fn spoken(time: Duration) -> String {
        let millis = time.as_millis();
        for (unit, size) in [("hour", 3_600_000), ("minute", 60_000), ("second", 1000)] {
            if millis >= size && millis.is_multiple_of(size) {
                let count = millis / size;
                let s = if count == 1 { "" } else { "s" };
                return format!("{count} {unit}{s}");
            }
        }
        format!("{} seconds", super::seconds(time))
    }

    /// What a deploy means for the objects in use.
    pub(crate) fn update_note(
        props: &WorkerProps,
        prior: Option<&WorkerProps>,
        given_changed: bool,
    ) -> Option<String> {
        let prior = prior?;
        let stays = |class: &String| {
            let previous = props.renamed_classes.get(class);
            prior.classes.contains(class) || previous.is_some_and(|p| prior.classes.contains(p))
        };
        if !props.classes.iter().any(stays) {
            return None;
        }
        let uploaded = |props: &WorkerProps| {
            let mut props = props.clone();
            props.public = false;
            props.object_updates = None;
            props.module.path.clear();
            if let Some(assets) = &mut props.assets {
                assets.path.clear();
            }
            json!(props)
        };
        if !given_changed && uploaded(props) == uploaded(prior) {
            return (props.object_updates != prior.object_updates).then(|| {
                "a change of .object_updates() counts from the next upload, and alone uploads nothing".to_owned()
            });
        }
        let longest = match props.object_updates {
            Some(Updates::AtOnce) => Duration::ZERO,
            Some(Updates::Within(longest)) => longest,
            None => Duration::from_secs(300),
        };
        Some(match longest.is_zero() {
            true => "objects in use start again with the new code within seconds; a request already running goes on with the old, and can no longer write".to_owned(),
            false => format!(
                "objects in use can go on with the old code for up to {}, and then start again with the new",
                spoken(longest)
            ),
        })
    }

    pub(crate) fn removed<'a>(
        props: &'a WorkerProps,
        prior: Option<&'a WorkerProps>,
    ) -> Vec<&'a String> {
        let had: &[String] = prior.map_or(&[], |prior| &prior.classes);
        let renamed = |class: &String| props.renamed_classes.values().any(|old| old == class);
        (had.iter())
            .filter(|class| !props.classes.contains(class) && !renamed(class))
            .collect()
    }

    /// The reasons in Cloudflare's refusal of a Worker's exports, each as
    /// its scenario, its class and the scripts that still bind the class:
    /// from the [details](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/)
    /// of each error, else from the `[scenario] class 'Name'` in its
    /// message.
    pub(crate) fn reasons(errors: &[Value]) -> Vec<(String, String, Vec<String>)> {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let mut reasons = Vec::new();
        for error in errors {
            if let Some(details) = error["meta"]["details"].as_array() {
                for detail in details {
                    let scripts = detail["referencing_scripts"]
                        .as_array()
                        .into_iter()
                        .flatten();
                    let scripts = scripts.map(text).collect();
                    reasons.push((text(&detail["scenario"]), text(&detail["class"]), scripts));
                }
                continue;
            }
            for part in text(&error["message"]).split('[').skip(1) {
                let Some((scenario, rest)) = part.split_once(']') else {
                    continue;
                };
                let class = rest
                    .strip_prefix(" class '")
                    .and_then(|r| r.split_once('\''));
                let class = class.map_or("", |(class, _)| class).to_owned();
                reasons.push((scenario.to_owned(), class, Vec::new()));
            }
        }
        reasons.retain(|(scenario, _, _)| {
            !scenario.is_empty()
                && scenario
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_')
        });
        reasons
    }

    pub(crate) fn unreconciled(
        scenario: &str,
        class: &str,
        ours: &[String],
        theirs: &[String],
    ) -> String {
        let class = match class {
            "" => "of this Worker".to_owned(),
            class => class.to_owned(),
        };
        let who = |names: &[String]| match names {
            [one] => (
                format!("the Worker {one}"),
                "binds",
                "that binding",
                one.clone(),
            ),
            _ => (
                format!("the Workers {}", names.join(" and ")),
                "bind",
                "those bindings",
                "them".to_owned(),
            ),
        };
        let mut said = Vec::new();
        if scenario == "tombstone_delete_blocked_by_external_bindings" && !ours.is_empty() {
            let (who, binds, that, them) = who(ours);
            said.push(format!(
                "Cloudflare keeps the Durable Object class {class}, which {who} of this stack and stage still {binds}. When this deploy drops {that}, deploy again once it has landed, which finishes the removal; when it deletes {them}, keep hosting {class} until a deploy has deleted {them}, since a deploy that fails deletes nothing"
            ));
        }
        if scenario == "tombstone_delete_blocked_by_external_bindings" && !theirs.is_empty() {
            let (who, binds, that, _) = who(theirs);
            said.push(format!(
                "Cloudflare keeps the Durable Object class {class}, which {who}, outside this stack and stage, still {binds}: remove {that}, then deploy again"
            ));
        }
        if !said.is_empty() {
            return said.join("; ");
        }
        match scenario {
            "orphaned_provisioned_namespace" | "provisioned_class_missing_from_config" => format!(
                "Cloudflare has objects of the Durable Object class {class} on this Worker, which the stage's state does not record: host {class} again with .hosts() and deploy, then remove it"
            ),
            "tombstone_renamed_to_occupied" => format!(
                "Cloudflare already has a Durable Object class {class} on this Worker, so no class can be renamed into it"
            ),
            _ => format!(
                "Cloudflare refused the Durable Object class {class} of this Worker ({scenario})"
            ),
        }
    }

    pub(crate) fn storage<'a>(
        script: &str,
        classes: impl IntoIterator<Item = &'a String>,
    ) -> Vec<Unseen> {
        (classes.into_iter())
            .map(|class| Unseen {
                what: format!(
                    "the storage of every object of the Durable Object class {class} in the Worker {script}"
                ),
                why: "Cloudflare does not show what a class's objects store".to_owned(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Counter {
        name: String,
        count: Cell<u64>,
    }

    #[object]
    impl Object for Counter {
        const CLASS: &'static str = "Counter";
        type Given = ();

        async fn start(_: State, _: &()) -> spelter::Result<Self> {
            Err(spelter::Error::msg("a native test makes its own counters"))
        }

        async fn fetch(&self, _: &(), _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(self.name.clone()))
        }

        #[call]
        async fn add(&self, _: &(), n: u64) -> spelter::Result<u64> {
            self.count.set(self.count.get() + n);
            Ok(self.count.get())
        }

        #[call]
        async fn refuse(&self, _: &()) -> spelter::Result<()> {
            Err(spelter::Error::conflict("the counter is full"))
        }

        #[call]
        async fn ordered(&self, _: &()) -> spelter::Result<Ordered> {
            Ok(Ordered(vec![("z".into(), 1), ("a".into(), 2)]))
        }

        #[call]
        async fn big(&self, _: &(), n: u128) -> spelter::Result<u128> {
            Ok(n)
        }

        #[call]
        async fn echo(&self, _: &(), value: Option<f64>) -> spelter::Result<Option<f64>> {
            Ok(value)
        }

        #[call]
        async fn infinite(&self, _: &()) -> spelter::Result<Vec<f32>> {
            Ok(vec![1.0, f32::NEG_INFINITY])
        }
    }

    #[derive(Debug, PartialEq)]
    struct Ordered(Vec<(String, u64)>);

    impl serde::Serialize for Ordered {
        fn serialize<S: serde::Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let mut map = to.serialize_map(Some(self.0.len()))?;
            for (key, value) in &self.0 {
                map.serialize_entry(key, value)?;
            }
            map.end()
        }
    }

    impl<'de> serde::Deserialize<'de> for Ordered {
        fn deserialize<D: serde::Deserializer<'de>>(
            from: D,
        ) -> std::result::Result<Self, D::Error> {
            struct Entries;
            impl<'de> serde::de::Visitor<'de> for Entries {
                type Value = Ordered;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a map")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<Ordered, A::Error> {
                    let mut entries = Vec::new();
                    while let Some(entry) = map.next_entry()? {
                        entries.push(entry);
                    }
                    Ok(Ordered(entries))
                }
            }
            from.deserialize_map(Entries)
        }
    }

    fn counters() -> Objects<Counter> {
        Objects::serving((), |id| Counter {
            name: id.to_owned(),
            count: Cell::new(0),
        })
    }

    #[tokio::test]
    async fn an_answer_keeps_the_order_of_a_map_and_a_number_beyond_u64() {
        let one = counters().named("one").unwrap();
        let ordered = Ordered(vec![("z".into(), 1), ("a".into(), 2)]);
        assert_eq!(one.ordered().await.unwrap(), ordered);
        assert_eq!(one.big(u128::MAX).await.unwrap(), u128::MAX);
    }

    #[tokio::test]
    async fn a_number_that_is_not_finite_is_refused_where_it_is_written() {
        let one = counters().named("one").unwrap();
        let sent = one.echo(Some(f64::NAN)).await.unwrap_err();
        assert_eq!(sent.kind(), spelter::ErrorKind::Invalid);
        assert_eq!(
            sent.to_string(),
            "the call echo of the Durable Object class Counter cannot send its arguments: they hold a number that is not finite, which JSON cannot carry"
        );
        let answered = one.infinite().await.unwrap_err();
        assert_eq!(answered.kind(), spelter::ErrorKind::Invalid);
        assert_eq!(
            answered.to_string(),
            "the call infinite of the Durable Object class Counter cannot send its answer: it holds a number that is not finite, which JSON cannot carry"
        );
        assert_eq!(one.echo(Some(1.5)).await.unwrap(), Some(1.5));
        assert_eq!(one.echo(None).await.unwrap(), None);
    }

    #[tokio::test]
    async fn serving_objects_answer_calls_and_requests_with_one_object_per_name() {
        let counters = counters();
        let one = counters.named("one").unwrap();
        assert_eq!(one.add(2).await.unwrap(), 2);
        assert_eq!(counters.named("one").unwrap().add(3).await.unwrap(), 5);
        assert_eq!(counters.named("two").unwrap().add(1).await.unwrap(), 1);
        let (first, second) = (counters.unique().unwrap(), counters.unique().unwrap());
        assert_ne!(first.id(), second.id());
        assert_eq!(
            counters.with_id(first.id()).unwrap().add(4).await.unwrap(),
            4
        );
        let refused = one.refuse().await.unwrap_err();
        assert_eq!(refused.kind(), spelter::ErrorKind::Conflict);
        assert_eq!(refused.to_string(), "the counter is full");
        let answered = one.fetch(Request::get("/")).await.unwrap();
        assert_eq!(answered.text_body().await.unwrap(), "one");
        let answering = Objects::<Counter>::answering(|_, _| async { Ok(Response::ok("")) });
        let refused = answering.named("one").unwrap().add(1).await.unwrap_err();
        assert_eq!(refused.kind(), spelter::ErrorKind::Invalid);
    }

    #[tokio::test]
    async fn a_call_the_same_build_does_not_know_is_a_defect() {
        let one = counters().named("one").unwrap();
        let shout: spelter::Result<()> = __private::call(&one, "shout", "shout() -> ()", ()).await;
        assert_eq!(shout.unwrap_err().kind(), spelter::ErrorKind::Other);
        let add = "add(n: u64) -> u64";
        let unread: spelter::Result<u64> = __private::call(&one, "add", add, ("two",)).await;
        let unread = unread.unwrap_err();
        assert_eq!(unread.kind(), spelter::ErrorKind::Other);
        assert!(unread.to_string().starts_with(
            "the Durable Object class Counter cannot read the arguments of the call add ("
        ));
    }

    #[test]
    fn an_upload_carries_every_step_and_names_them_while_they_fit() {
        let of = |class: &str, steps: Vec<&'static str>| {
            let steps = schema(&steps);
            crate::worker::Schemas::from([(class.to_owned(), steps)])
        };
        let long = "CREATE TABLE a_name_that_goes_on_for_longer_than_anybody_reads (id)";
        let text = written(&of("Room", vec![long, "SELECT 1"])).unwrap();
        let read = read(&text).unwrap();
        assert_eq!(read["Room"][0].begins, long[..60]);
        assert_eq!(read["Room"][1].begins, "SELECT 1");
        assert_eq!(written(&read).unwrap(), text);
        let many = written(&of("Room", vec![long; 600])).unwrap();
        assert!(many.len() <= 5000, "{}", many.len());
        let read = super::deploy::read(&many).unwrap();
        assert_eq!(read["Room"].len(), 600);
        assert!(
            schema(&[long])[0]
                .digest
                .starts_with(&read["Room"][599].digest)
        );
        assert_eq!(written(&read).unwrap(), many);
        let step = super::step(1, &read["Room"][1].begins);
        assert_eq!(step, "step 2 of the schema");
        assert_eq!(written(&Default::default()), None);
    }

    #[test]
    fn a_refusal_without_details_is_read_from_its_message() {
        let message = "Durable Object exports reconciliation failed: [orphaned_provisioned_namespace] class 'Bar': A namespace exists for 'Bar' but no `exports` entry declares it. [see the docs]";
        let errors = [serde_json::json!({"code": 100402, "message": message})];
        let read = vec![(
            "orphaned_provisioned_namespace".into(),
            "Bar".into(),
            vec![],
        )];
        assert_eq!(reasons(&errors), read);
    }

    #[tokio::test]
    async fn answering_objects_tell_their_objects_apart_and_pass_errors_on() {
        let objects = Objects::<()>::answering(|id, _: Request| async move {
            if id == "broken" {
                return Err(spelter::Error::msg("the object broke"));
            }
            Ok(Response::ok(id))
        });
        let named = objects.named("room").unwrap();
        assert_eq!(named.id(), "room");
        let (one, two) = (objects.unique().unwrap(), objects.unique().unwrap());
        assert_ne!(one.id(), two.id());
        let again = objects.with_id(one.id()).unwrap();
        let answer = again.fetch(Request::get("/")).await.unwrap();
        assert_eq!(answer.text_body().await.unwrap(), one.id());
        let broken = objects
            .named("broken")
            .unwrap()
            .fetch(Request::get("/"))
            .await;
        assert_eq!(broken.unwrap_err().to_string(), "the object broke");
    }
}
