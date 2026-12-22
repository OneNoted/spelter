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
//!     type Given = ChatDeps;
//!
//!     async fn start(state: State, _: &ChatDeps) -> Result<Self> {
//!         state.storage().sql().exec("CREATE TABLE IF NOT EXISTS said (line TEXT)", None)?;
//!         Ok(Room { state })
//!     }
//!
//!     async fn fetch(&self, _: &ChatDeps, request: Request) -> Result<Response> {
//!         let count = self.state.storage().sql().exec("SELECT COUNT(*) AS n FROM said", None)?;
//!         Ok(Response::ok(format!("{:?}", count.column_names())))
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

use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

pub use ::worker::durable::{State, Storage};
pub use ::worker::{SqlStorage, WebSocket, WebSocketIncomingMessage as Message};
pub use spelter_cloudflare_macros::object;

use ::worker::wasm_bindgen_futures::JsFuture;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};

use crate::binding::{Allow, binding_name, binding_name_of};
use crate::worker::{Env, Request, Response, Target, Worker};

pub(crate) mod finite;

/// A Durable Object class in Rust: what one object keeps and how it answers.
/// Cloudflare makes an object on first use and runs one call of it at a time.
pub trait Object: Sized + 'static {
    /// The name Cloudflare knows the class by: a JavaScript identifier, unique
    /// in its Worker. Changing it is a rename; see
    /// [`Draft::class_renamed_from`](crate::worker::Draft::class_renamed_from).
    const CLASS: &'static str;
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

    /// Runs when the alarm set with [`Storage::set_alarm`] goes off.
    fn alarm(&self, _given: &Self::Given) -> impl Future<Output = spelter::Result<()>> {
        async { Err(missing::<Self>("alarm")) }
    }

    /// A message on a WebSocket the object accepted with
    /// [`State::accept_web_socket`], which Cloudflare may [hibernate](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#websocket-hibernation-api) in between.
    fn websocket_message(
        &self,
        _given: &Self::Given,
        _socket: WebSocket,
        _message: Message,
    ) -> impl Future<Output = spelter::Result<()>> {
        async { Err(missing::<Self>("WebSocket message")) }
    }

    /// The peer closed an accepted WebSocket.
    fn websocket_close(
        &self,
        _given: &Self::Given,
        _socket: WebSocket,
        _code: usize,
        _reason: String,
        _clean: bool,
    ) -> impl Future<Output = spelter::Result<()>> {
        async { Ok(()) }
    }

    /// An accepted WebSocket failed. Cloudflare closes it after this.
    fn websocket_error(
        &self,
        _given: &Self::Given,
        _socket: WebSocket,
        _error: spelter::Error,
    ) -> impl Future<Output = spelter::Result<()>> {
        async { Ok(()) }
    }

    #[doc(hidden)]
    const CALLS: &'static [&'static str] = &[];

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
/// function, and [`Objects::serving`] runs the class's own code, for a native
/// test.
pub struct Objects<C, H = Here> {
    namespace: Lookup,
    class: PhantomData<fn() -> (C, H)>,
}

enum Lookup {
    Live(::worker::ObjectNamespace, Option<String>),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Testing {
        made: std::cell::Cell<u64>,
        object: Box<dyn Fn(String) -> (Target, Calls)>,
    },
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

#[cfg(not(spelter_function))]
thread_local! {
    static CALLING: std::cell::RefCell<Option<Vec<(String, &'static str)>>> =
        const { std::cell::RefCell::new(None) };
}

fn calls<C: Object>(_binding: &str) {
    #[cfg(not(spelter_function))]
    if !C::CALLS.is_empty() {
        CALLING.with_borrow_mut(|calling| {
            if let Some(calling) = calling {
                calling.push((_binding.to_owned(), C::CLASS));
            }
        });
    }
}

#[cfg(not(spelter_function))]
pub(crate) fn calling<T>(given: impl FnOnce() -> T) -> (T, Vec<(String, &'static str)>) {
    CALLING.with_borrow_mut(|calling| *calling = Some(Vec::new()));
    let given = given();
    (
        given,
        CALLING.with_borrow_mut(Option::take).unwrap_or_default(),
    )
}

// Durable Object stubs support RPC from this compatibility date, on the Worker that holds them.
// https://developers.cloudflare.com/workers/configuration/compatibility-flags/
#[cfg(not(spelter_function))]
const RPC: &str = "2024-04-03";

#[cfg(not(spelter_function))]
pub(crate) fn too_early(calling: &[(String, &'static str)], date: &str) -> Option<String> {
    let (binding, class) = calling.first().filter(|_| date < RPC)?;
    Some(format!(
        "the binding {binding} makes calls to the Durable Object class {class}, which need a compatibility date of {RPC} or later, and the Worker has {date}: write .compatibility_date(\"{RPC}\") or a later date"
    ))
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

impl<C, W, B> Bindings<Worker> for Objects<C, On<W>>
where
    C: Object,
    W: Declare<Resource = Worker<B>> + Default + 'static,
    B: Bindings<Worker>,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = format!("{}_{}", binding_name_of::<W>(), binding_name(C::CLASS));
        calls::<C>(&name);
        let target = cx.resolve::<W>();
        let binding = name.clone();
        cx.require(&target, "classes", move |id, classes| {
            let hosted = classes
                .and_then(|classes| classes.as_array())
                .is_some_and(|classes| classes.iter().any(|class| class == C::CLASS));
            (!hosted).then(|| {
                format!(
                    "the binding {binding} reaches the Durable Object class {} of the Worker {id}, which does not host it; host it there with .hosts(), or bind the Worker that does",
                    C::CLASS
                )
            })
        });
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
            let calls = Calls::Answering(Arc::new(|_, _| {
                Box::pin(async {
                    Err(spelter::Error::invalid(
                        "objects from Objects::answering answer only requests: make them with Objects::serving to answer calls",
                    ))
                })
            }));
            (target, calls)
        })
    }

    #[cfg(all(feature = "testing", not(spelter_function)))]
    fn testing(object: impl Fn(String) -> (Target, Calls) + 'static) -> Self {
        Objects {
            namespace: Lookup::Testing {
                made: std::cell::Cell::new(0),
                object: Box::new(object),
            },
            class: PhantomData,
        }
    }

    /// The same object wherever it is asked for, made on first use.
    pub fn named(&self, name: &str) -> spelter::Result<Stub<C>> {
        self.stub(Some(name), |namespace| namespace.id_from_name(name))
    }

    /// A new object with an ID no other has.
    pub fn unique(&self) -> spelter::Result<Stub<C>> {
        self.stub(None, |namespace| namespace.unique_id())
    }

    /// The object with an ID from [`Stub::id`].
    pub fn with_id(&self, id: &str) -> spelter::Result<Stub<C>> {
        self.stub(Some(id), |namespace| namespace.id_from_string(id))
    }

    fn stub<'a>(
        &'a self,
        _given: Option<&str>,
        id: impl FnOnce(&'a ::worker::ObjectNamespace) -> ::worker::Result<::worker::ObjectId<'a>>,
    ) -> spelter::Result<Stub<C>> {
        match &self.namespace {
            Lookup::Live(namespace, build) => {
                let id = id(namespace).map_err(crate::refusal::worker)?;
                let stub = id.get_stub().map_err(crate::refusal::worker)?;
                let calls = stub.into_rpc::<Rpc>();
                let fetcher = calls
                    .clone()
                    .unchecked_into::<::worker::worker_sys::Fetcher>();
                Ok(Stub {
                    id: id.to_string(),
                    target: Target::Live(::worker::Fetcher::from(fetcher)),
                    calls: Calls::Live(calls, build.clone()),
                    class: PhantomData,
                })
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Lookup::Testing { made, object } => {
                let id = _given.map_or_else(
                    || {
                        made.set(made.get() + 1);
                        format!("{:064x}", made.get())
                    },
                    str::to_owned,
                );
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
    /// Objects that run the class's own code in a native test, each made
    /// with `make` from its ID on first use and kept. A call goes through
    /// the same encoding as on Cloudflare.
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
                }) as Rc<dyn Running>
            });
            let (fetching, calling) = (object.clone(), object.clone());
            let target = Target::Answering(Arc::new(move |request| {
                let object = fetching.clone();
                Box::pin(async move { object.fetch(request).await })
            }));
            let calls = Calls::Answering(Arc::new(move |name, arguments| {
                let object = calling.clone();
                Box::pin(async move { Ok(object.call(name.to_owned(), arguments, None).await) })
            }));
            (target, calls)
        })
    }
}

/// One object of the class `C`. The calls of a class marked with
/// [`object`] are methods of its stub.
pub struct Stub<C> {
    id: String,
    target: Target,
    calls: Calls,
    class: PhantomData<fn() -> C>,
}

// The class from `durable()` in entry.mjs answers calls with one public method, which Workers RPC exposes.
// https://developers.cloudflare.com/durable-objects/best-practices/create-durable-object-stubs-and-send-requests/
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(extends = ::worker::js_sys::Object)]
    #[derive(Clone)]
    type Rpc;

    #[wasm_bindgen(method, catch, js_name = spelterCall)]
    fn spelter_call(
        this: &Rpc,
        name: &str,
        arguments: &str,
        build: Option<String>,
    ) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
}

enum Calls {
    Live(Rpc, Option<String>),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(
        Arc<dyn Fn(&'static str, String) -> LocalBoxFuture<'static, spelter::Result<String>>>,
    ),
}

impl Calls {
    fn build(&self) -> Option<&str> {
        match self {
            Calls::Live(_, build) => build.as_deref(),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Calls::Answering(_) => None,
        }
    }

    async fn call(
        &self,
        class: &str,
        name: &'static str,
        arguments: String,
    ) -> spelter::Result<String> {
        match self {
            Calls::Live(rpc, build) => {
                let thrown = |error: JsValue| {
                    let error = crate::refusal::worker(::worker::Error::from(error));
                    match error.to_string().contains("spelterCall") {
                        true => spelter::Error::not_ready(format!(
                            "the class {class} answers no calls: {SKEW}"
                        )),
                        false => error,
                    }
                };
                let promise = rpc.spelter_call(name, &arguments, build.clone());
                let promise = promise.map_err(thrown)?;
                let reply = JsFuture::from(promise).await.map_err(thrown)?;
                reply.as_string().ok_or_else(|| {
                    spelter::Error::not_ready(format!(
                        "the class {class} answered the call {name} with no text: {SKEW}"
                    ))
                })
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Calls::Answering(answer) => answer(name, arguments).await,
        }
    }
}

const SKEW: &str = "an object can run the code of another deploy for a short while after a deploy";

fn mismatch(same: bool, what: String) -> spelter::Error {
    match same {
        true => spelter::Error::msg(format!(
            "{what}, though the caller runs the same build, so this is a defect and not a rollout"
        )),
        false => spelter::Error::not_ready(format!(
            "{what}: the class runs the code of another deploy, as an object can for a short while after a deploy"
        )),
    }
}

fn kind_name(kind: spelter::ErrorKind) -> &'static str {
    match kind {
        spelter::ErrorKind::NotFound => "not_found",
        spelter::ErrorKind::Conflict => "conflict",
        spelter::ErrorKind::NotReady => "not_ready",
        spelter::ErrorKind::Invalid => "invalid",
        _ => "other",
    }
}

#[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
pub(crate) fn reply(
    class: &str,
    name: &str,
    (ours, theirs): (Option<&str>, Option<&str>),
    outcome: __private::Outcome,
) -> String {
    use __private::Outcome;
    let same = ours == theirs;
    let refused = |error: spelter::Error| {
        let error =
            serde_json::json!({"kind": kind_name(error.kind()), "message": error.to_string()});
        serde_json::json!({ "error": error }).to_string()
    };
    let reply = match outcome {
        Outcome::Answered(answer) => format!("{{\"ok\":{answer}}}"),
        Outcome::Failed(error) => refused(error),
        Outcome::NotFinite => refused(spelter::Error::invalid(format!(
            "the call {name} of the Durable Object class {class} cannot send its answer: it holds a number that is not finite, which JSON cannot carry"
        ))),
        Outcome::Unknown => refused(mismatch(
            same,
            format!("the class {class} answers no call {name}"),
        )),
        Outcome::Unread(error) => refused(mismatch(
            same,
            format!("the class {class} cannot read the arguments of the call {name} ({error})"),
        )),
    };
    format!(
        "{{\"build\":{},\"reply\":{reply}}}",
        serde_json::json!(ours)
    )
}

fn read<T: serde::de::DeserializeOwned>(
    class: &str,
    name: &str,
    ours: Option<&str>,
    reply: &str,
) -> spelter::Result<T> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Reply<T> {
        Ok(T),
        Error { kind: String, message: String },
    }
    #[derive(serde::Deserialize)]
    struct Envelope<T> {
        reply: Reply<T>,
    }
    #[derive(serde::Deserialize)]
    struct Build {
        build: Option<String>,
    }
    match serde_json::from_str(reply) {
        Ok(Envelope {
            reply: Reply::Ok(answer),
        }) => Ok(answer),
        Ok(Envelope {
            reply: Reply::Error { kind, message },
        }) => {
            let kind = [
                spelter::ErrorKind::NotFound,
                spelter::ErrorKind::Conflict,
                spelter::ErrorKind::NotReady,
                spelter::ErrorKind::Invalid,
            ]
            .into_iter()
            .find(|known| kind_name(*known) == kind)
            .unwrap_or_default();
            Err(spelter::Error::new(kind, message))
        }
        Err(error) => {
            let theirs = serde_json::from_str::<Build>(reply).ok();
            let same = theirs.is_some_and(|theirs| theirs.build.as_deref() == ours);
            Err(mismatch(
                same,
                format!(
                    "the answer of the class {class} to the call {name} cannot be read ({error})"
                ),
            ))
        }
    }
}

#[doc(hidden)]
pub mod __private {
    pub use crate::worker::{Request, Response};
    pub use spelter::Result;
    pub use std::future::Future;

    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use super::{Object, Stub};

    pub enum Outcome {
        Answered(String),
        Failed(spelter::Error),
        NotFinite,
        Unknown,
        Unread(String),
    }

    pub fn no_fetch(class: &str) -> spelter::Error {
        spelter::Error::msg(format!(
            "the class {class} answers only calls, not requests"
        ))
    }

    pub fn arguments<T: DeserializeOwned>(arguments: &str) -> std::result::Result<T, Outcome> {
        serde_json::from_str(arguments).map_err(|error| Outcome::Unread(error.to_string()))
    }

    pub fn answer<T: Serialize>(answer: Result<T>) -> Outcome {
        match answer {
            Ok(answer) if !super::finite::finite(&answer) => Outcome::NotFinite,
            Ok(answer) => match serde_json::to_string(&answer) {
                Ok(answer) => Outcome::Answered(answer),
                Err(error) => Outcome::Failed(error.into()),
            },
            Err(error) => Outcome::Failed(error),
        }
    }

    pub fn call<'a, C: Object, A: Serialize, T: DeserializeOwned>(
        stub: &'a Stub<C>,
        name: &'static str,
        arguments: A,
    ) -> impl Future<Output = Result<T>> + use<'a, C, A, T> {
        let arguments = match super::finite::finite(&arguments) {
            true => serde_json::to_string(&arguments).map_err(spelter::Error::from),
            false => Err(spelter::Error::invalid(format!(
                "the call {name} of the Durable Object class {} cannot send its arguments: they hold a number that is not finite, which JSON cannot carry",
                C::CLASS
            ))),
        };
        async move {
            let reply = stub.calls.call(C::CLASS, name, arguments?).await?;
            super::read(C::CLASS, name, stub.calls.build(), &reply)
        }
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
    fn alarm(&self) -> LocalBoxFuture<'_, spelter::Result<()>>;
    fn message(
        &self,
        socket: WebSocket,
        message: Message,
    ) -> LocalBoxFuture<'_, spelter::Result<()>>;
    fn close(
        &self,
        socket: WebSocket,
        code: usize,
        reason: String,
        clean: bool,
    ) -> LocalBoxFuture<'_, spelter::Result<()>>;
    fn error(
        &self,
        socket: WebSocket,
        error: spelter::Error,
    ) -> LocalBoxFuture<'_, spelter::Result<()>>;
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
}

impl<C: Object> Running for Live<C> {
    fn fetch(&self, request: Request) -> LocalBoxFuture<'_, spelter::Result<Response>> {
        Box::pin(self.object.fetch(&self.given, request))
    }
    fn alarm(&self) -> LocalBoxFuture<'_, spelter::Result<()>> {
        Box::pin(self.object.alarm(&self.given))
    }
    fn message(
        &self,
        socket: WebSocket,
        message: Message,
    ) -> LocalBoxFuture<'_, spelter::Result<()>> {
        Box::pin(self.object.websocket_message(&self.given, socket, message))
    }
    fn close(
        &self,
        socket: WebSocket,
        code: usize,
        reason: String,
        clean: bool,
    ) -> LocalBoxFuture<'_, spelter::Result<()>> {
        let closed = self
            .object
            .websocket_close(&self.given, socket, code, reason, clean);
        Box::pin(closed)
    }
    fn error(
        &self,
        socket: WebSocket,
        error: spelter::Error,
    ) -> LocalBoxFuture<'_, spelter::Result<()>> {
        Box::pin(self.object.websocket_error(&self.given, socket, error))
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
            reply(C::CLASS, &name, builds, outcome)
        })
    }
}

pub(crate) type Start<B> = Arc<
    dyn Fn(
            Rc<B>,
            State,
            Option<String>,
        ) -> LocalBoxFuture<'static, spelter::Result<Rc<dyn Running>>>
        + Send
        + Sync,
>;

pub(crate) fn start<C: Object>() -> Start<C::Given> {
    Arc::new(|given: Rc<C::Given>, state: State, build: Option<String>| {
        Box::pin(async move {
            let object = C::start(state, &given).await?;
            Ok(Rc::new(Live::<C> {
                given,
                object,
                build,
            }) as Rc<dyn Running>)
        })
    })
}

#[cfg(not(spelter_function))]
pub(crate) use deploy::*;

#[cfg(not(spelter_function))]
mod deploy {
    use std::collections::BTreeMap;

    use serde_json::{Map, Value, json};
    use spelter::Unseen;

    use crate::worker::WorkerProps;

    /// The module a Worker that hosts classes is uploaded with: the built
    /// module, and each class as a [named export](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/#omitting-a-class-from-exports).
    pub(crate) const MAIN: &str = "spelter.mjs";

    pub(crate) fn exports_classes(props: &WorkerProps) -> bool {
        !props.classes.is_empty() || !props.workflows.is_empty()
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
        notes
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

#[cfg(all(test, feature = "testing"))]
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

    #[test]
    fn a_call_one_side_cannot_follow_is_a_rollout_only_between_two_builds() {
        let ours = Some("one");
        let unknown = |builds| {
            let reply = reply("Room", "shout", builds, __private::Outcome::Unknown);
            read::<()>("Room", "shout", ours, &reply).unwrap_err()
        };
        let defect = unknown((ours, ours));
        assert_eq!(defect.kind(), spelter::ErrorKind::Other);
        assert_eq!(
            defect.to_string(),
            "the class Room answers no call shout, though the caller runs the same build, so this is a defect and not a rollout"
        );
        let rollout = unknown((Some("two"), ours));
        assert_eq!(rollout.kind(), spelter::ErrorKind::NotReady);
        assert_eq!(
            rollout.to_string(),
            "the class Room answers no call shout: the class runs the code of another deploy, as an object can for a short while after a deploy"
        );
        let text = __private::answer(Ok("three"));
        let defect = reply("Room", "say", (ours, ours), text);
        let defect = read::<u64>("Room", "say", ours, &defect).unwrap_err();
        assert_eq!(defect.kind(), spelter::ErrorKind::Other);
        assert!(
            defect
                .to_string()
                .starts_with("the answer of the class Room to the call say cannot be read (")
        );
        let text = __private::answer(Ok("three"));
        let rollout = reply("Room", "say", (Some("two"), ours), text);
        let rollout = read::<u64>("Room", "say", ours, &rollout).unwrap_err();
        assert_eq!(rollout.kind(), spelter::ErrorKind::NotReady);
    }

    #[tokio::test]
    async fn a_call_the_same_build_does_not_know_is_a_defect() {
        let one = counters().named("one").unwrap();
        let shout: spelter::Result<()> = __private::call(&one, "shout", ()).await;
        assert_eq!(shout.unwrap_err().kind(), spelter::ErrorKind::Other);
        let unread: spelter::Result<u64> = __private::call(&one, "add", ("two",)).await;
        let unread = unread.unwrap_err();
        assert_eq!(unread.kind(), spelter::ErrorKind::Other);
        assert!(
            unread
                .to_string()
                .starts_with("the class Counter cannot read the arguments of the call add (")
        );
    }

    #[test]
    fn a_reply_reads_back_as_the_answer_or_the_error_with_its_kind() {
        let answered = reply(
            "Room",
            "said",
            (None, None),
            __private::answer(Ok(["a", "b"])),
        );
        let lines: Vec<String> = read("Room", "said", None, &answered).unwrap();
        assert_eq!(lines, ["a", "b"]);
        let closed = spelter::Error::conflict("the room is closed");
        let refused = reply(
            "Room",
            "said",
            (None, None),
            __private::Outcome::Failed(closed),
        );
        let refused = read::<Vec<String>>("Room", "said", None, &refused).unwrap_err();
        assert_eq!(refused.kind(), spelter::ErrorKind::Conflict);
        assert_eq!(refused.to_string(), "the room is closed");
        let unknown = reply(
            "Room",
            "shout",
            (Some("two"), None),
            __private::Outcome::Unknown,
        );
        let unknown = read::<()>("Room", "shout", None, &unknown).unwrap_err();
        assert_eq!(unknown.kind(), spelter::ErrorKind::NotReady);
    }

    #[test]
    fn an_answer_is_read_as_its_type_and_an_error_keeps_its_kind() {
        let heard: u64 = read(
            "Room",
            "say",
            None,
            r#"{"build": null, "reply": {"ok": 3}}"#,
        )
        .unwrap();
        assert_eq!(heard, 3);
        let refused = r#"{"build": null, "reply": {"error": {"kind": "conflict", "message": "the room is closed"}}}"#;
        let refused = read::<u64>("Room", "say", None, refused).unwrap_err();
        assert_eq!(refused.kind(), spelter::ErrorKind::Conflict);
        assert_eq!(refused.to_string(), "the room is closed");
        let older = r#"{"build": "one", "reply": {"ok": "three"}}"#;
        let older = read::<u64>("Room", "say", Some("two"), older).unwrap_err();
        assert_eq!(older.kind(), spelter::ErrorKind::NotReady);
        let before = read::<u64>("Room", "say", Some("two"), r#"{"ok": 3}"#).unwrap_err();
        assert_eq!(before.kind(), spelter::ErrorKind::NotReady);
        let unread = __private::arguments::<(String,)>("[3]").err().unwrap();
        let unread = reply("Room", "say", (Some("one"), None), unread);
        let unread = read::<()>("Room", "say", None, &unread).unwrap_err();
        assert_eq!(unread.kind(), spelter::ErrorKind::NotReady);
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
