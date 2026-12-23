//! Workflows: runs of Rust that Cloudflare keeps step by step, so a step that
//! finished is [not run again](https://developers.cloudflare.com/workflows/build/rules-of-workflows/)
//! when the run resumes after a sleep, an event or a restart.
//!
//! A workflow is a Rust type that implements [`Workflow`], run by the Worker
//! that [`runs`](crate::worker::Draft::runs) it and given what that Worker is
//! given. A Worker reaches a workflow only through a [`Workflows`] field:
//! `Workflows<W>` for one it runs, `Workflows<W, On<H>>` for one the Worker `H`
//! runs. An event reaches a workflow only when the workflow [`Accepts`] it.
//!
//! ```no_run
//! use std::time::Duration;
//! use spelter::prelude::*;
//! use spelter_cloudflare::workflows::{self, Event, Status, Step, Workflows};
//! use spelter_cloudflare::worker::{Request, Response, Worker};
//!
//! #[derive(serde::Serialize, serde::Deserialize)]
//! pub struct Order { id: String }
//!
//! #[derive(serde::Serialize, serde::Deserialize)]
//! pub struct Paid { reference: String }
//!
//! impl workflows::Signal for Paid {
//!     const TYPE: &'static str = "paid";
//! }
//!
//! pub struct Checkout;
//!
//! impl workflows::Accepts<Paid> for Checkout {}
//!
//! impl workflows::Workflow for Checkout {
//!     const NAME: &'static str = "Checkout";
//!     type Given = ApiDeps;
//!     type Params = Order;
//!     type Output = String;
//!
//!     async fn run(_: &ApiDeps, event: Event<Order>, step: &Step<Self>) -> Result<String> {
//!         let held = step.run("hold", || async { Ok(event.params.id.clone()) }).await?;
//!         step.sleep("settle", Duration::from_secs(60)).await?;
//!         let paid: Paid = step.wait("payment", Duration::from_secs(86_400)).await?;
//!         Ok(format!("{held} paid with {}", paid.reference))
//!     }
//! }
//!
//! declare! {
//!     pub Api: Worker<ApiDeps> = Worker::new("Api").handler(fetch).runs::<Checkout>();
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     checkouts: Workflows<Checkout>,
//! }
//!
//! async fn fetch(deps: &ApiDeps, _: Request) -> Result<Response> {
//!     let instance = deps.checkouts.start(&Order { id: "o-1".into() }).await?;
//!     instance.send(&Paid { reference: "p-7".into() }).await?;
//!     Ok(match instance.status().await? {
//!         Status::Complete(said) => Response::ok(said),
//!         status => Response::ok(status.to_string()),
//!     })
//! }
//! ```

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ::worker::js_sys::{self, Function, Promise};
use ::worker::wasm_bindgen_futures::JsFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};

pub use crate::durable::{Here, On};

use crate::binding::{Allow, binding_name, binding_name_of};
use crate::worker::{DeclaredWorker, Env, Worker};

#[cfg(all(feature = "testing", not(spelter_function)))]
mod memory;

mod events;
#[cfg(not(spelter_function))]
pub(crate) use events::unheard;
pub use events::{
    Change, Destination, Run, Runs, Source, Subscription, SubscriptionAttrs,
    SubscriptionAttrsOutputs, SubscriptionProps,
};

/// A workflow written in Rust: how one instance runs, from its params to
/// its output.
pub trait Workflow: Sized + 'static {
    /// The name of the workflow's class, and the end of the name Cloudflare
    /// knows the workflow by: letters, digits and `_`, not starting with a
    /// digit. Changing it makes a new workflow and deletes the old one with
    /// its instances.
    const NAME: &'static str;
    /// Its Worker's capabilities.
    type Given: Bindings<Worker>;
    /// What an instance is started with.
    type Params: Serialize + DeserializeOwned + 'static;
    /// What a finished instance answers.
    type Output: Serialize + DeserializeOwned + 'static;

    /// Run one instance. Only what a [`Step`] gives back is kept: code between
    /// steps runs again when the instance resumes.
    fn run(
        given: &Self::Given,
        event: Event<Self::Params>,
        step: &Step<Self>,
    ) -> impl Future<Output = spelter::Result<Self::Output>>;
}

/// An event a workflow can wait for, known by its type.
pub trait Signal: Serialize + DeserializeOwned + 'static {
    /// Letters, digits, `-` and `_`, at most 100.
    const TYPE: &'static str;
}

/// The workflow waits for the event `E`, so a caller may send it one.
#[diagnostic::on_unimplemented(
    message = "the workflow `{Self}` does not accept the event `{E}`",
    label = "not an event this workflow waits for",
    note = "write `impl workflows::Accepts<{E}> for {Self} {{}}` where the workflow waits for it"
)]
pub trait Accepts<E: Signal>: Workflow {}

/// How an instance was started.
pub struct Event<P> {
    pub params: P,
    /// The instance's ID.
    pub instance: String,
    pub started: SystemTime,
}

/// The steps of one instance. A step's value is kept under its name, so a
/// name must come out the same each time the code runs.
pub struct Step<W> {
    steps: Steps,
    workflow: PhantomData<fn() -> W>,
}

enum Steps {
    Live {
        step: JsStep,
        non_retryable: Function,
    },
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Rc<memory::Mailbox>),
}

/// How a step that fails is tried again, instead of
/// [Cloudflare's default](https://developers.cloudflare.com/workflows/build/sleeping-and-retrying/).
/// A step that fails with [`ErrorKind::Invalid`](spelter::ErrorKind::Invalid)
/// is not tried again.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Retries {
    retries: Limit,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Limit {
    limit: u32,
    delay: u64,
    backoff: &'static str,
}

impl Retries {
    /// At most `limit` tries after the first, `delay` apart.
    pub fn new(limit: u32, delay: Duration) -> Self {
        let delay = delay.as_millis() as u64;
        let retries = Limit {
            limit,
            delay,
            backoff: "constant",
        };
        Retries {
            retries,
            timeout: None,
        }
    }

    /// Each delay is twice the one before.
    pub fn exponential(mut self) -> Self {
        self.retries.backoff = "exponential";
        self
    }

    /// Each delay grows by `delay`.
    pub fn linear(mut self) -> Self {
        self.retries.backoff = "linear";
        self
    }

    /// A try that runs longer fails.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout.as_millis() as u64);
        self
    }
}

impl<W: Workflow> Step<W> {
    /// Run `step` once and keep its value; a run that resumes gets the kept
    /// value without running it again. Cloudflare documents a limit of
    /// [1 MiB](https://developers.cloudflare.com/workflows/reference/limits/) for it.
    pub async fn run<T, F, Fut>(&self, name: &str, step: F) -> spelter::Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnMut() -> Fut,
        Fut: Future<Output = spelter::Result<T>>,
    {
        self.attempt(name, None, step).await
    }

    /// [`Step::run`], tried again as `retries` says.
    pub async fn run_with<T, F, Fut>(
        &self,
        name: &str,
        retries: Retries,
        step: F,
    ) -> spelter::Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnMut() -> Fut,
        Fut: Future<Output = spelter::Result<T>>,
    {
        self.attempt(name, Some(retries), step).await
    }

    async fn attempt<T, F, Fut>(
        &self,
        name: &str,
        retries: Option<Retries>,
        mut step: F,
    ) -> spelter::Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnMut() -> Fut,
        Fut: Future<Output = spelter::Result<T>>,
    {
        let unkept = || {
            format!(
                "the step {name} of the workflow {} cannot keep its value",
                W::NAME
            )
        };
        match &self.steps {
            Steps::Live {
                step: js,
                non_retryable,
            } => {
                use spelter::futures::future::{Either, select};
                let asks = Asks::default();
                let asked = asks.clone();
                let callback =
                    wasm_bindgen::closure::Closure::<dyn FnMut() -> Promise>::new(move || {
                        let asked = asked.clone();
                        Promise::new(&mut |resolve, reject| asked.push(resolve, reject))
                    });
                let callback: &Function = callback.as_ref().unchecked_ref();
                let started = match retries {
                    Some(retries) => js.run_with(name, &object(&retries)?, callback),
                    None => js.run(name, callback),
                };
                let mut done = JsFuture::from(crate::js(started)?);
                loop {
                    match select(&mut done, asks.next()).await {
                        Either::Left((kept, _)) => return read(&text(&kept.map_err(given_up)?)),
                        Either::Right(((resolve, reject), _)) => {
                            let ran = step().await.and_then(|value| write(unkept, &value));
                            let _ = match ran {
                                Ok(value) => resolve.call1(&JsValue::NULL, &value.into()),
                                Err(error) => {
                                    reject.call1(&JsValue::NULL, &thrown(non_retryable, &error))
                                }
                            };
                        }
                    }
                }
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Steps::Memory(_) => {
                let tries = retries.map_or(TRIED_AGAIN, |retries| retries.retries.limit) + 1;
                let mut tried = 0;
                let value = loop {
                    tried += 1;
                    match step().await {
                        Ok(value) => break value,
                        Err(error)
                            if tried == tries || error.kind() == spelter::ErrorKind::Invalid =>
                        {
                            return Err(error);
                        }
                        Err(_) => {}
                    }
                };
                read(&memory::documented(unkept, write(unkept, &value)?)?)
            }
        }
    }

    /// Sleep without holding the instance; Cloudflare wakes it after
    /// `duration`.
    pub async fn sleep(&self, name: &str, duration: Duration) -> spelter::Result<()> {
        match &self.steps {
            Steps::Live { step, .. } => {
                settled(step.sleep(name, duration.as_millis() as f64)).await?;
                Ok(())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Steps::Memory(_) => Ok(()),
        }
    }

    /// Sleep until `until`.
    pub async fn sleep_until(&self, name: &str, until: SystemTime) -> spelter::Result<()> {
        match &self.steps {
            Steps::Live { step, .. } => {
                let at = until.duration_since(UNIX_EPOCH).unwrap_or_default();
                settled(step.sleep_until(name, at.as_millis() as f64)).await?;
                Ok(())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Steps::Memory(_) => Ok(()),
        }
    }

    /// Wait for the event `E`, which can arrive before the wait does. The
    /// wait fails when none arrives within `timeout`.
    pub async fn wait<E: Signal>(&self, name: &str, timeout: Duration) -> spelter::Result<E>
    where
        W: Accepts<E>,
    {
        match &self.steps {
            Steps::Live { step, .. } => {
                let options =
                    serde_json::json!({"type": E::TYPE, "timeout": timeout.as_millis() as u64});
                let event = settled(step.wait_for_event(name, &object(&options)?)).await?;
                let payload = js_sys::Reflect::get(&event, &"payload".into()).map_err(js_error)?;
                read(&text(&payload))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Steps::Memory(mailbox) => mailbox.wait(E::TYPE).await,
        }
    }
}

// A step without its own retries is tried again five times.
// https://developers.cloudflare.com/workflows/build/sleeping-and-retrying/
#[cfg(all(feature = "testing", not(spelter_function)))]
const TRIED_AGAIN: u32 = 5;

#[derive(Default)]
struct Tries {
    settles: std::collections::VecDeque<(Function, Function)>,
    waker: Option<std::task::Waker>,
}

#[derive(Clone, Default)]
struct Asks(Rc<std::cell::RefCell<Tries>>);

impl Asks {
    fn push(&self, resolve: Function, reject: Function) {
        let mut tries = self.0.borrow_mut();
        tries.settles.push_back((resolve, reject));
        if let Some(waker) = tries.waker.take() {
            waker.wake();
        }
    }

    fn next(&self) -> impl Future<Output = (Function, Function)> + Unpin + '_ {
        std::future::poll_fn(|cx| {
            let mut tries = self.0.borrow_mut();
            match tries.settles.pop_front() {
                Some(settle) => std::task::Poll::Ready(settle),
                None => {
                    tries.waker = Some(cx.waker().clone());
                    std::task::Poll::Pending
                }
            }
        })
    }
}

/// The workflow `W`, to start instances of and reach them, and no other.
///
/// `Workflows<W>` binds a workflow this Worker runs, under the workflow's
/// name: `Workflows<Checkout>` is `CHECKOUT`. `Workflows<W, On<H>>` binds one
/// the Worker `H` runs, under both names: `API_CHECKOUT`.
///
/// With the `testing` feature, [`Workflows::running`] runs the workflow in
/// the test itself.
pub struct Workflows<W: Workflow, H = Here> {
    engine: Engine<JsWorkflow, W>,
    place: PhantomData<fn() -> H>,
}

enum Engine<J, W: Workflow> {
    Live(J, PhantomData<fn() -> W>),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Rc<memory::Engine<W>>),
}

fn reach(name: &str, workflow: &str, script: Option<Input<serde_json::Value>>) -> Input<Allow> {
    let mut fields = vec![
        ("workflow_name", Input::from(workflow.to_owned()).erase()),
        ("class_name", Input::from(workflow.to_owned()).erase()),
    ];
    fields.extend(script.map(|script| ("script_name", script)));
    Allow::binding(name, "workflow", fields)
}

async fn binding<W: Workflow, H>(name: String, env: &Env) -> spelter::Result<Workflows<W, H>> {
    let found = js_sys::Reflect::get(env, &JsValue::from(&name)).ok();
    let found = found.filter(|found| !found.is_undefined());
    let found =
        found.ok_or_else(|| spelter::Error::invalid(format!("the binding {name} is missing")))?;
    Ok(Workflows {
        engine: Engine::Live(found.unchecked_into(), PhantomData),
        place: PhantomData,
    })
}

impl<W: Workflow> Bindings<Worker> for Workflows<W> {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name(W::NAME);
        let grant = Grant::new("Cloudflare.Workflow.Workflows", name.clone());
        Ok(grant.allow(reach(&name, W::NAME, None)))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        binding(name, env).await
    }
}

impl<W, H> Bindings<Worker> for Workflows<W, On<H>>
where
    W: Workflow,
    H: DeclaredWorker,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = format!("{}_{}", binding_name_of::<H>(), binding_name(W::NAME));
        let target = H::resolve(cx);
        let words = ["workflows", "the workflow", "run"];
        crate::worker::exports(cx, &target, words, &name, W::NAME);
        let grant = Grant::new("Cloudflare.Workflow.Workflows", name.clone());
        let script = Input::from(&target.name).erase();
        Ok(grant
            .may("start and reach the instances of", &target)
            .allow(reach(&name, W::NAME, Some(script))))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        binding(name, env).await
    }
}

impl<W: Workflow, H> Workflows<W, H> {
    /// A workflow that runs in the test itself: a step that fails is tried
    /// again at once as on Cloudflare, a sleep returns at once, a wait takes
    /// an event sent with [`Instance::send`] and waits for one with no
    /// timeout, and a step's timeout is not kept to. `start` runs the
    /// instance at once up to its first wait, and code between steps runs
    /// once.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn running(given: W::Given) -> Self {
        Self::running_with(|_| given)
    }

    /// [`Workflows::running`] for a Worker that binds the workflow it runs:
    /// `given` gets that binding, which reaches the same instances.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn running_with(given: impl FnOnce(Workflows<W>) -> W::Given) -> Self {
        let engine = Rc::new(memory::Engine::new());
        engine.give(given(Workflows {
            engine: Engine::Memory(engine.clone()),
            place: PhantomData,
        }));
        Workflows {
            engine: Engine::Memory(engine),
            place: PhantomData,
        }
    }

    /// Start an instance with a new ID.
    pub async fn start(&self, params: &W::Params) -> spelter::Result<Instance<W>> {
        self.create(None, params).await
    }

    /// Start an instance with this ID: letters, digits, `-` and `_`, at most
    /// 100. An ID in use, or kept for its retention, is refused as a conflict.
    pub async fn start_with_id(
        &self,
        id: &str,
        params: &W::Params,
    ) -> spelter::Result<Instance<W>> {
        self.create(Some(id), params).await
    }

    async fn create(&self, id: Option<&str>, params: &W::Params) -> spelter::Result<Instance<W>> {
        let unstarted = || format!("the workflow {} cannot be started", W::NAME);
        let params = write(unstarted, params)?;
        match &self.engine {
            Engine::Live(workflow, _) => {
                let mut options = serde_json::json!({ "params": params });
                if let Some(id) = id {
                    options["id"] = serde_json::json!(id);
                }
                let created = settled(workflow.create(&object(&options)?)).await?;
                Ok(Instance::live(created.unchecked_into()))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Engine::Memory(engine) => {
                let params = memory::documented(unstarted, params)?;
                let id = engine.start(id, params).await?;
                Ok(Instance {
                    id,
                    engine: Engine::Memory(engine.clone()),
                })
            }
        }
    }

    /// The instance with this ID.
    pub async fn get(&self, id: &str) -> spelter::Result<Instance<W>> {
        match &self.engine {
            Engine::Live(workflow, _) => {
                let found = settled(workflow.get(id)).await?;
                Ok(Instance::live(found.unchecked_into()))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Engine::Memory(engine) => engine.get(id).map(|id| Instance {
                id,
                engine: Engine::Memory(engine.clone()),
            }),
        }
    }
}

/// One instance of the workflow `W`.
pub struct Instance<W: Workflow> {
    id: String,
    engine: Engine<JsInstance, W>,
}

/// Where an instance is, as Cloudflare reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status<O> {
    Queued,
    Running,
    Paused,
    Waiting,
    WaitingForPause,
    Terminated,
    /// It failed with this message.
    Errored(String),
    Complete(O),
    /// A state this version of Spelter does not know.
    Other(String),
}

impl<O> fmt::Display for Status<O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Paused => "paused",
            Status::Waiting => "waiting",
            Status::WaitingForPause => "waiting for pause",
            Status::Terminated => "terminated",
            Status::Errored(error) => return write!(f, "errored: {error}"),
            Status::Complete(_) => "complete",
            Status::Other(status) => status,
        })
    }
}

impl<W: Workflow> Instance<W> {
    fn live(instance: JsInstance) -> Self {
        Instance {
            id: instance.id(),
            engine: Engine::Live(instance, PhantomData),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub async fn status(&self) -> spelter::Result<Status<W::Output>> {
        match &self.engine {
            Engine::Live(instance, _) => {
                let reported = settled(instance.status()).await?;
                let field =
                    |name: &str| js_sys::Reflect::get(&reported, &name.into()).unwrap_or_default();
                let status = field("status").as_string().unwrap_or_default();
                let error = js_sys::Reflect::get(&field("error"), &"message".into()).ok();
                let error = error
                    .and_then(|message| message.as_string())
                    .unwrap_or_default();
                status_of(&status, error, || read(&text(&field("output"))))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Engine::Memory(engine) => engine.status(&self.id),
        }
    }

    /// Send the event `E`, which the instance takes when it waits for one, or
    /// keeps until it does.
    pub async fn send<E: Signal>(&self, event: &E) -> spelter::Result<()>
    where
        W: Accepts<E>,
    {
        let unsent = || {
            format!(
                "the event {} cannot be sent to the workflow {}",
                E::TYPE,
                W::NAME
            )
        };
        let event = write(unsent, event)?;
        match &self.engine {
            Engine::Live(instance, _) => {
                let event = serde_json::json!({"type": E::TYPE, "payload": event});
                settled(instance.send_event(&object(&event)?)).await?;
                Ok(())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Engine::Memory(engine) => {
                let event = memory::documented(unsent, event)?;
                engine.send(&self.id, E::TYPE, &event).await
            }
        }
    }

    pub async fn pause(&self) -> spelter::Result<()> {
        self.change(Command::Pause).await
    }

    pub async fn resume(&self) -> spelter::Result<()> {
        self.change(Command::Resume).await
    }

    pub async fn terminate(&self) -> spelter::Result<()> {
        self.change(Command::Terminate).await
    }

    /// Start the instance again from its first step, with its params.
    pub async fn restart(&self) -> spelter::Result<()> {
        self.change(Command::Restart).await
    }

    async fn change(&self, change: Command) -> spelter::Result<()> {
        match &self.engine {
            Engine::Live(instance, _) => {
                settled(match change {
                    Command::Pause => instance.pause(),
                    Command::Resume => instance.resume(),
                    Command::Terminate => instance.terminate(),
                    Command::Restart => instance.restart(),
                })
                .await?;
                Ok(())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Engine::Memory(engine) => engine.change(&self.id, change).await,
        }
    }
}

#[derive(Clone, Copy)]
enum Command {
    Pause,
    Resume,
    Terminate,
    Restart,
}

fn status_of<O>(
    status: &str,
    error: String,
    output: impl FnOnce() -> spelter::Result<O>,
) -> spelter::Result<Status<O>> {
    Ok(match status {
        "queued" => Status::Queued,
        "running" => Status::Running,
        "paused" => Status::Paused,
        "waiting" => Status::Waiting,
        "waitingForPause" => Status::WaitingForPause,
        "terminated" => Status::Terminated,
        "errored" => Status::Errored(error),
        "complete" => Status::Complete(output()?),
        other => Status::Other(other.to_owned()),
    })
}

/// The JSON text every value crosses Cloudflare as, in a native test too.
fn write<T: Serialize + ?Sized>(
    what: impl FnOnce() -> String,
    value: &T,
) -> spelter::Result<String> {
    let written = match crate::calls::finite::unwritable(value) {
        None => serde_json::to_string(value).map_err(|error| error.to_string()),
        Some(why) => Err(format!("it holds {why}")),
    };
    written.map_err(|why| spelter::Error::invalid(format!("{}: {why}", what())))
}

fn read<T: DeserializeOwned>(text: &str) -> spelter::Result<T> {
    Ok(serde_json::from_str(text)?)
}

fn text(value: &JsValue) -> String {
    let given = || js_sys::JSON::stringify(value).ok()?.as_string();
    value
        .as_string()
        .or_else(given)
        .unwrap_or_else(|| "null".to_owned())
}

fn object<T: Serialize>(value: &T) -> spelter::Result<JsValue> {
    crate::js(js_sys::JSON::parse(&serde_json::to_string(value)?))
}

fn js_error(error: JsValue) -> spelter::Error {
    ::worker::Error::from(error).into()
}

// A duplicate ID is refused as "(instance.already_exists)".
// https://developers.cloudflare.com/workflows/build/workers-api/
async fn settled(promise: Result<Promise, JsValue>) -> spelter::Result<JsValue> {
    let error = match JsFuture::from(crate::js(promise)?).await {
        Ok(settled) => return Ok(settled),
        Err(error) => js_error(error),
    };
    match error.to_string().contains("instance.already_exists") {
        true => Err(spelter::Error::conflict(error.to_string())),
        false => Err(error),
    }
}

// A step that throws NonRetryableError is not tried again.
// https://developers.cloudflare.com/workflows/build/workers-api/
fn thrown(non_retryable: &Function, error: &spelter::Error) -> JsValue {
    let message = JsValue::from(error.to_string());
    if error.kind() == spelter::ErrorKind::Invalid
        && let Ok(error) = js_sys::Reflect::construct(non_retryable, &js_sys::Array::of1(&message))
    {
        return error;
    }
    js_sys::Error::new(&error.to_string()).into()
}

/// The error of a step that is not tried again, in the program's own words
/// and of the kind it had. Cloudflare hands back an `Error` whose message
/// starts with the name of a `NonRetryableError`.
fn given_up(error: JsValue) -> spelter::Error {
    let message = js_sys::Reflect::get(&error, &"message".into()).ok();
    match message.and_then(|message| message.as_string()) {
        Some(message) => own_words(message),
        None => js_error(error),
    }
}

fn own_words(message: String) -> spelter::Error {
    match message.strip_prefix("NonRetryableError: ") {
        Some(refused) => spelter::Error::invalid(refused),
        None => spelter::Error::msg(message),
    }
}

#[wasm_bindgen]
extern "C" {
    type JsStep;

    #[wasm_bindgen(method, catch, js_name = "do")]
    fn run(this: &JsStep, name: &str, callback: &Function) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = "do")]
    fn run_with(
        this: &JsStep,
        name: &str,
        config: &JsValue,
        callback: &Function,
    ) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn sleep(this: &JsStep, name: &str, milliseconds: f64) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = sleepUntil)]
    fn sleep_until(this: &JsStep, name: &str, milliseconds: f64) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = waitForEvent)]
    fn wait_for_event(this: &JsStep, name: &str, options: &JsValue) -> Result<Promise, JsValue>;

    type JsWorkflow;

    #[wasm_bindgen(method, catch)]
    fn create(this: &JsWorkflow, options: &JsValue) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn get(this: &JsWorkflow, id: &str) -> Result<Promise, JsValue>;

    type JsInstance;

    #[wasm_bindgen(method, getter)]
    fn id(this: &JsInstance) -> String;

    #[wasm_bindgen(method, catch)]
    fn status(this: &JsInstance) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn pause(this: &JsInstance) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn resume(this: &JsInstance) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn terminate(this: &JsInstance) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn restart(this: &JsInstance) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = sendEvent)]
    fn send_event(this: &JsInstance, event: &JsValue) -> Result<Promise, JsValue>;
}

pub(crate) type Runner<B> = Arc<
    dyn Fn(Rc<B>, JsValue, JsValue, Function) -> LocalBoxFuture<'static, spelter::Result<JsValue>>
        + Send
        + Sync,
>;

#[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
pub(crate) fn run<W: Workflow>() -> Runner<W::Given> {
    Arc::new(
        |given: Rc<W::Given>, event: JsValue, step: JsValue, non_retryable: Function| {
            Box::pin(async move {
                let field =
                    |name: &str| js_sys::Reflect::get(&event, &name.into()).unwrap_or_default();
                let started = js_sys::Date::from(field("timestamp")).get_time();
                let event = Event {
                    params: read(&text(&field("payload")))?,
                    instance: field("instanceId").as_string().unwrap_or_default(),
                    started: UNIX_EPOCH + Duration::from_millis(started.max(0.0) as u64),
                };
                let step = Step {
                    steps: Steps::Live {
                        step: step.unchecked_into(),
                        non_retryable,
                    },
                    workflow: PhantomData,
                };
                let output = W::run(&given, event, &step).await?;
                let unkept = || format!("the workflow {} cannot keep its output", W::NAME);
                write(unkept, &output).map(JsValue::from)
            })
        },
    )
}

#[cfg(not(spelter_function))]
pub(crate) use deploy::*;

#[cfg(not(spelter_function))]
mod deploy {
    use crate::worker::WorkerProps;

    // Workflows need this compatibility date or a later one.
    // https://developers.cloudflare.com/workflows/build/workers-api/
    const DATE: &str = "2024-10-22";

    // A Workflow's name: 1 to 64 of letters, digits, '-' and '_', not starting with '-'.
    // https://developers.cloudflare.com/api/resources/workflows/methods/update/
    const LONGEST: usize = 64;

    /// The name Cloudflare knows the workflow `name` of the Worker `script` by.
    pub(crate) fn named(script: &str, name: &str) -> String {
        format!("{script}-{}", name.to_ascii_lowercase())
    }

    pub(crate) fn invalid(
        workflows: &[String],
        classes: &[String],
        binds: bool,
        date: &str,
    ) -> Option<String> {
        for (index, workflow) in workflows.iter().enumerate() {
            let first = workflow.chars().next();
            if !first.is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                || !workflow
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Some(format!(
                    "the workflow {workflow:?} needs a name of letters, digits and '_', not starting with a digit"
                ));
            }
            if let Some(refusal) = crate::durable::unexportable("workflow", workflow) {
                return Some(refusal);
            }
            if let Some(twin) =
                (workflows[..index].iter()).find(|w| w.eq_ignore_ascii_case(workflow))
            {
                return Some(match twin == workflow {
                    true => format!("the Worker runs two workflows named {workflow}"),
                    false => format!(
                        "the Worker runs the workflows {twin} and {workflow}, which Cloudflare would give one name, since it names a workflow in lower case: rename one of them"
                    ),
                });
            }
            if classes.contains(workflow) {
                return Some(format!(
                    "the Worker exports {workflow} both as a Durable Object class and as a workflow; rename one of them"
                ));
            }
        }
        if (binds || !workflows.is_empty()) && date < DATE {
            return Some(format!(
                "the Worker runs or binds a workflow, which needs a compatibility date of {DATE} or later, and it has {date}: write .compatibility_date(\"{DATE}\") or a later date"
            ));
        }
        None
    }

    pub(crate) fn too_long(script: &str, props: &WorkerProps) -> Option<String> {
        let (workflow, named) = (props.workflows.iter())
            .map(|workflow| (workflow, named(script, workflow)))
            .find(|(_, named)| named.len() > LONGEST)?;
        Some(format!(
            "the workflow {workflow} would be named {named}, {} characters, and Cloudflare allows {LONGEST}: give the workflow, the stack or the Worker a shorter name",
            named.len()
        ))
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;
    use spelter::ErrorKind;
    use std::cell::Cell;

    thread_local! {
        static HELD: Cell<u32> = const { Cell::new(0) };
        static TRIED: Cell<u32> = const { Cell::new(0) };
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Paid {
        amount: f64,
    }

    impl Signal for Paid {
        const TYPE: &'static str = "paid";
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Noted;

    impl Signal for Noted {
        const TYPE: &'static str = "noted";
    }

    struct Checkout;

    impl Accepts<Paid> for Checkout {}
    impl Accepts<Noted> for Checkout {}

    impl Workflow for Checkout {
        const NAME: &'static str = "Checkout";
        type Given = ();
        type Params = f64;
        type Output = String;

        async fn run(_: &(), event: Event<f64>, step: &Step<Self>) -> spelter::Result<String> {
            let held: f64 = step
                .run("hold", || async {
                    HELD.with(|held| held.set(held.get() + 1));
                    Ok(event.params * 2.0)
                })
                .await?;
            step.sleep("settle", Duration::from_secs(3600)).await?;
            let paid: Paid = step.wait("payment", Duration::from_secs(60)).await?;
            Ok(format!(
                "{} held {held}, paid {}",
                event.instance, paid.amount
            ))
        }
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Flaky {
        fails: u32,
        retries: Option<u32>,
        invalid: bool,
        times: f64,
    }

    struct Gauge;

    impl Workflow for Gauge {
        const NAME: &'static str = "Gauge";
        type Given = ();
        type Params = Flaky;
        type Output = f64;

        async fn run(_: &(), event: Event<Flaky>, step: &Step<Self>) -> spelter::Result<f64> {
            let flaky = &event.params;
            let attempt = || async move {
                TRIED.with(|tried| tried.set(tried.get() + 1));
                match TRIED.with(Cell::get) <= flaky.fails {
                    true if flaky.invalid => Err(spelter::Error::invalid("refused for good")),
                    true => Err(spelter::Error::msg("not yet")),
                    false => Ok(TRIED.with(Cell::get)),
                }
            };
            let tried = match flaky.retries {
                Some(limit) => {
                    let retries = Retries::new(limit, Duration::from_secs(1)).exponential();
                    step.run_with("flaky", retries, attempt).await?
                }
                None => step.run("flaky", attempt).await?,
            };
            Ok(f64::from(tried) * flaky.times)
        }
    }

    async fn gauge(fails: u32, retries: Option<u32>, invalid: bool) -> (Status<f64>, u32) {
        TRIED.with(|tried| tried.set(0));
        let flaky = Flaky {
            fails,
            retries,
            invalid,
            times: 1.0,
        };
        let gauges = Workflows::<Gauge>::running(());
        let status = gauges.start(&flaky).await.unwrap().status().await.unwrap();
        (status, TRIED.with(Cell::get))
    }

    #[test]
    fn a_step_that_failed_for_good_keeps_its_words_and_its_kind() {
        let refused = super::own_words("NonRetryableError: never paid".to_owned());
        assert_eq!(refused.kind(), spelter::ErrorKind::Invalid);
        assert_eq!(refused.to_string(), "never paid");
        let late = "WorkflowTimeoutError: Execution timed out after 60ms";
        assert_eq!(super::own_words(late.to_owned()).to_string(), late);
    }

    #[tokio::test]
    async fn an_instance_runs_each_step_once_sleeps_at_once_and_waits_for_its_event() {
        HELD.with(|held| held.set(0));
        let checkouts = Workflows::<Checkout>::running(());
        let instance = checkouts.start(&1.5).await.unwrap();
        assert_eq!(instance.status().await.unwrap(), Status::Running);
        instance.send(&Noted).await.unwrap();
        assert_eq!(instance.status().await.unwrap(), Status::Running);
        instance.send(&Paid { amount: 7.5 }).await.unwrap();
        let done = Status::Complete(format!("{} held 3, paid 7.5", instance.id()));
        assert_eq!(instance.status().await.unwrap(), done);
        let again = checkouts.get(instance.id()).await.unwrap();
        assert_eq!(again.status().await.unwrap(), done);
        assert_eq!(HELD.with(Cell::get), 1);
        let late = instance.send(&Paid { amount: 1.0 }).await.unwrap_err();
        assert_eq!(late.kind(), ErrorKind::Invalid);
        assert_eq!(
            late.to_string(),
            format!(
                "the instance {} of the workflow Checkout has finished and takes no more events",
                instance.id()
            )
        );
        let paused = instance.pause().await.unwrap_err();
        assert_eq!(
            paused.to_string(),
            format!(
                "the instance {} of the workflow Checkout has finished",
                instance.id()
            )
        );
        instance.restart().await.unwrap();
        assert_eq!(instance.status().await.unwrap(), Status::Running);
        assert_eq!(HELD.with(Cell::get), 2);
        let other = checkouts.start(&1.0).await.unwrap();
        assert_ne!(other.id(), instance.id());
    }

    #[tokio::test]
    async fn an_instance_keeps_an_event_while_paused_and_a_terminated_one_takes_none() {
        let checkouts = Workflows::<Checkout>::running(());
        let instance = checkouts.start_with_id("order-1", &2.0).await.unwrap();
        assert_eq!(instance.id(), "order-1");
        instance.pause().await.unwrap();
        assert_eq!(instance.status().await.unwrap(), Status::Paused);
        instance.send(&Paid { amount: 1.0 }).await.unwrap();
        assert_eq!(instance.status().await.unwrap(), Status::Paused);
        instance.resume().await.unwrap();
        let done = Status::Complete("order-1 held 4, paid 1".to_owned());
        assert_eq!(instance.status().await.unwrap(), done);
        let taken = checkouts.start_with_id("order-1", &2.0).await;
        let taken = taken.map(|_| ()).unwrap_err();
        assert_eq!(taken.kind(), ErrorKind::Conflict);
        assert_eq!(
            taken.to_string(),
            "the workflow Checkout already has an instance order-1"
        );
        let stopped = checkouts.start_with_id("order-2", &2.0).await.unwrap();
        stopped.terminate().await.unwrap();
        assert_eq!(stopped.status().await.unwrap(), Status::Terminated);
        let sent = stopped.send(&Paid { amount: 1.0 }).await.unwrap_err();
        assert_eq!(sent.kind(), ErrorKind::Invalid);
        let missing = checkouts.get("order-3").await.map(|_| ()).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::NotFound);
        assert_eq!(
            missing.to_string(),
            "the workflow Checkout has no instance order-3"
        );
    }

    #[test]
    fn a_value_json_would_read_back_as_another_is_refused_where_it_is_written() {
        let collapsed = write(|| "the value".to_owned(), &Some(None::<u64>)).unwrap_err();
        assert_eq!(
            collapsed.to_string(),
            "the value: it holds Some of a value JSON writes as null, such as Some(None), which reads back as None"
        );
        let float = 0.985_690_694_632_869_5;
        assert_eq!(
            read::<f64>(&write(String::new, &float).unwrap()).unwrap(),
            float
        );
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Page(String);

    impl Signal for Page {
        const TYPE: &'static str = "page";
    }

    struct Pages;

    impl Accepts<Page> for Pages {}

    impl Workflow for Pages {
        const NAME: &'static str = "Pages";
        type Given = ();
        type Params = String;
        type Output = ();

        async fn run(_: &(), _: Event<String>, step: &Step<Self>) -> spelter::Result<()> {
            let page = step.wait::<Page>("page", Duration::from_secs(60));
            page.await.map(|_| ())
        }
    }

    #[tokio::test]
    async fn a_native_test_holds_a_program_to_the_size_cloudflare_documents() {
        let fits = "x".repeat(memory::LARGEST - 2);
        let step = Step::<Checkout> {
            steps: Steps::Memory(Rc::default()),
            workflow: PhantomData,
        };
        let tried = std::cell::Cell::new(0);
        let run = async |text: &str| {
            let attempt = || {
                tried.set(tried.get() + 1);
                let text = text.to_owned();
                async move { Ok(text) }
            };
            step.run("page", attempt).await
        };
        assert_eq!(run(&fits).await.unwrap(), fits);
        let large = format!("{fits}x");
        let refused = run(&large).await.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Invalid);
        assert_eq!(
            refused.to_string(),
            "the step page of the workflow Checkout cannot keep its value: it is 1048577 bytes of JSON, over the 1 MiB that Cloudflare documents as its limit. Put it in a bucket and pass its key"
        );
        assert_eq!(tried.get(), 2);
        assert!(write(String::new, &large).is_ok());

        let pages = Workflows::<Pages>::running(());
        let started = pages.start(&large).await.map(|_| ()).unwrap_err();
        assert!(
            started
                .to_string()
                .starts_with("the workflow Pages cannot be started: it is 1048577 bytes"),
            "{started}"
        );
        let page = pages.start(&fits).await.unwrap();
        let sent = page.send(&Page(large)).await.unwrap_err();
        assert!(
            sent.to_string().starts_with(
                "the event page cannot be sent to the workflow Pages: it is 1048577 bytes"
            ),
            "{sent}"
        );
        page.send(&Page(fits)).await.unwrap();
        assert_eq!(page.status().await.unwrap(), Status::Complete(()));
    }

    #[tokio::test]
    async fn a_number_that_is_not_finite_is_refused_where_it_is_written() {
        let checkouts = Workflows::<Checkout>::running(());
        let started = checkouts.start(&f64::INFINITY).await.map(|_| ());
        let started = started.unwrap_err();
        assert_eq!(started.kind(), ErrorKind::Invalid);
        assert_eq!(
            started.to_string(),
            "the workflow Checkout cannot be started: it holds a number that is not finite, which JSON cannot carry"
        );
        let doubled = checkouts.start(&f64::MAX).await.unwrap();
        assert_eq!(
            doubled.status().await.unwrap(),
            Status::Errored("the step hold of the workflow Checkout cannot keep its value: it holds a number that is not finite, which JSON cannot carry".to_owned())
        );
        let waiting = checkouts.start(&1.0).await.unwrap();
        let sent = waiting.send(&Paid { amount: f64::NAN }).await.unwrap_err();
        assert_eq!(sent.kind(), ErrorKind::Invalid);
        assert_eq!(
            sent.to_string(),
            "the event paid cannot be sent to the workflow Checkout: it holds a number that is not finite, which JSON cannot carry"
        );
        assert_eq!(waiting.status().await.unwrap(), Status::Running);
        TRIED.with(|tried| tried.set(0));
        let flaky = Flaky {
            fails: 1,
            retries: Some(1),
            invalid: false,
            times: f64::MAX,
        };
        let gauges = Workflows::<Gauge>::running(());
        let output = gauges.start(&flaky).await.unwrap().status().await.unwrap();
        assert_eq!(
            output,
            Status::Errored("the workflow Gauge cannot keep its output: it holds a number that is not finite, which JSON cannot carry".to_owned())
        );
    }

    #[tokio::test]
    async fn a_failing_step_is_tried_again_as_its_retries_say_and_an_invalid_one_is_not() {
        assert_eq!(gauge(5, None, false).await, (Status::Complete(6.0), 6));
        let given_up = Status::Errored("not yet".to_owned());
        assert_eq!(gauge(6, None, false).await, (given_up.clone(), 6));
        assert_eq!(gauge(2, Some(2), false).await, (Status::Complete(3.0), 3));
        assert_eq!(gauge(3, Some(2), false).await, (given_up, 3));
        let refused = Status::Errored("refused for good".to_owned());
        assert_eq!(gauge(3, Some(2), true).await, (refused.clone(), 1));
        assert_eq!(gauge(3, None, true).await, (refused, 1));
    }

    #[derive(spelter::Bindings)]
    struct ChainDeps {
        chain: Workflows<Chain>,
    }

    struct Chain;

    impl Workflow for Chain {
        const NAME: &'static str = "Chain";
        type Given = ChainDeps;
        type Params = u32;
        type Output = Vec<String>;

        async fn run(
            deps: &ChainDeps,
            event: Event<u32>,
            step: &Step<Self>,
        ) -> spelter::Result<Vec<String>> {
            if event.params == 0 {
                return Ok(Vec::new());
            }
            step.run("next", || async {
                let next = deps.chain.start(&(event.params - 1)).await?;
                let mut ids = vec![next.id().to_owned()];
                if let Status::Complete(later) = next.status().await? {
                    ids.extend(later);
                }
                Ok(ids)
            })
            .await
        }
    }

    #[tokio::test]
    async fn a_workflow_its_own_worker_binds_reaches_the_same_instances() {
        let chain = Workflows::<Chain>::running_with(|chain| ChainDeps { chain });
        let first = chain.start(&2).await.unwrap();
        let Status::Complete(ids) = first.status().await.unwrap() else {
            panic!("the chain did not finish");
        };
        assert_eq!(ids.len(), 2);
        for id in &ids {
            let started = chain.get(id).await.unwrap().status().await.unwrap();
            assert!(matches!(started, Status::Complete(_)), "{started:?}");
        }
    }

    struct Ordered(Vec<(&'static str, u32)>);

    impl serde::Serialize for Ordered {
        fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
            to.collect_map(self.0.iter().map(|(key, value)| (*key, *value)))
        }
    }

    #[test]
    fn a_value_crosses_as_its_json_text_with_its_order_and_its_large_numbers() {
        let what = || "the value".to_owned();
        let ordered = Ordered(vec![("z", 1), ("a", 2)]);
        assert_eq!(write(what, &ordered).unwrap(), r#"{"z":1,"a":2}"#);
        let keyed = std::collections::BTreeMap::from([(10u32, u128::MAX), (2, 1 << 60)]);
        let back: std::collections::BTreeMap<u32, u128> =
            read(&write(what, &keyed).unwrap()).unwrap();
        assert_eq!(back, keyed);
        let refused = write(what, &[f32::NAN]).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Invalid);
        assert_eq!(
            refused.to_string(),
            "the value: it holds a number that is not finite, which JSON cannot carry"
        );
    }

    struct Tuples;

    impl Workflow for Tuples {
        const NAME: &'static str = "Tuples";
        type Given = ();
        type Params = std::collections::HashMap<(u8, u8), u8>;
        type Output = ();

        async fn run(_: &(), _: Event<Self::Params>, _: &Step<Self>) -> spelter::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn params_json_cannot_carry_are_refused_where_they_are_given() {
        let tuples = Workflows::<Tuples>::running(());
        let params = std::collections::HashMap::from([((1, 2), 3)]);
        let refused = tuples.start(&params).await.map(|_| ()).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Invalid);
        assert_eq!(
            refused.to_string(),
            "the workflow Tuples cannot be started: key must be a string"
        );
    }

    #[test]
    fn a_name_javascript_or_the_module_already_uses_is_refused_for_every_export() {
        let names = [
            "default",
            "durable",
            "workflow",
            "WorkflowEntrypoint",
            "NonRetryableError",
            "let",
        ];
        for name in names {
            let said = format!(
                "needs another name, since JavaScript or the Worker's module already uses {name}"
            );
            let workflow = invalid(&[name.to_owned()], &[], false, "2026-01-01");
            assert_eq!(workflow, Some(format!("the workflow {name} {said}")));
            let class = crate::durable::invalid(&[name.to_owned()], &[]);
            assert_eq!(
                class,
                Some(format!("the Durable Object class {name} {said}"))
            );
            let entrypoint = crate::worker::rpc::invalid(&[name.to_owned()], &[], &[]);
            assert_eq!(
                entrypoint,
                Some(format!("the Worker entrypoint {name} {said}"))
            );
        }
        let named = |name: &str| vec![name.to_owned()];
        assert_eq!(
            invalid(&named("entrypoint"), &[], false, "2026-01-01"),
            None
        );
        assert_eq!(crate::durable::invalid(&named("entrypoint"), &[]), None);
        let used =
            "needs another name, since JavaScript or the Worker's module already uses entrypoint";
        let answers = named("Accounts");
        assert_eq!(
            crate::worker::rpc::invalid(&answers, &named("entrypoint"), &[]),
            Some(format!("the Durable Object class entrypoint {used}"))
        );
        assert_eq!(
            crate::worker::rpc::invalid(&answers, &[], &named("entrypoint")),
            Some(format!("the workflow entrypoint {used}"))
        );
        assert_eq!(
            crate::worker::rpc::invalid(&named("entrypoint"), &[], &[]),
            Some(format!("the Worker entrypoint entrypoint {used}"))
        );
        assert_eq!(
            crate::worker::rpc::invalid(&named("Room"), &named("Room"), &[]).unwrap(),
            "the Worker exports Room both as a Durable Object class and as a Worker entrypoint; rename one of them"
        );
        assert_eq!(
            crate::worker::rpc::invalid(&named("Checkout"), &[], &named("Checkout")).unwrap(),
            "the Worker exports Checkout both as a workflow and as a Worker entrypoint; rename one of them"
        );
    }

    #[test]
    fn a_status_reads_as_cloudflare_reports_it() {
        let read = |status: &str| status_of(status, "boom".to_owned(), || Ok(1u8)).unwrap();
        let states = [
            "queued",
            "running",
            "paused",
            "waiting",
            "waitingForPause",
            "terminated",
            "errored",
            "complete",
            "rollingBack",
        ];
        let said: Vec<String> = states.iter().map(|s| read(s).to_string()).collect();
        assert_eq!(
            said,
            [
                "queued",
                "running",
                "paused",
                "waiting",
                "waiting for pause",
                "terminated",
                "errored: boom",
                "complete",
                "rollingBack"
            ]
        );
        assert_eq!(read("complete"), Status::Complete(1));
        assert_eq!(read("rollingBack"), Status::Other("rollingBack".to_owned()));
    }

    #[test]
    fn retries_are_written_as_cloudflare_reads_them() {
        let config = |retries: Retries| serde_json::to_value(retries).unwrap();
        let plain = Retries::new(3, Duration::from_secs(2));
        assert_eq!(
            config(plain),
            serde_json::json!({"retries": {"limit": 3, "delay": 2000, "backoff": "constant"}})
        );
        let grown = plain.linear().timeout(Duration::from_secs(30));
        assert_eq!(
            config(grown),
            serde_json::json!({"retries": {"limit": 3, "delay": 2000, "backoff": "linear"}, "timeout": 30000})
        );
        assert_eq!(
            config(plain.exponential())["retries"]["backoff"],
            "exponential"
        );
    }
}
