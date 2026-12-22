//! [workers-rs registers a start function](https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker/src/init.rs#L31-L33), so wasm-bindgen
//! [skips automatic discovery of `main`](https://github.com/wasm-bindgen/wasm-bindgen/blob/c93b8ae848d4d9e6beaeaf9516e18a7cadd818a2/crates/cli-support/src/wit/mod.rs#L219-L221).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use ::worker::js_sys::Function;
use ::worker::wasm_bindgen::JsValue;
use spelter::futures::future::LocalBoxFuture;
use spelter::{App, Bindings, Error, Wired};

use super::{Body, Env, Handlers, Request, Response, Worker};
use crate::cron::Tick;
use crate::durable::{Running, State};
use crate::queues::Delivered;

const FUNCTION: &str = "SPELTER_FUNCTION";
const STAGE: &str = "SPELTER_STAGE";

trait Dispatch {
    fn fetch(&self, request: Request) -> LocalBoxFuture<'static, spelter::Result<Response>>;
    fn queue(&self, key: &str, batch: Delivered) -> LocalBoxFuture<'static, spelter::Result<()>>;
    fn scheduled(&self, tick: Tick) -> LocalBoxFuture<'static, spelter::Result<()>>;
    fn start(
        &self,
        class: &str,
        state: State,
        build: Option<String>,
    ) -> LocalBoxFuture<'static, spelter::Result<Rc<dyn Running>>>;
    fn workflow(
        &self,
        name: &str,
        event: JsValue,
        step: JsValue,
        non_retryable: Function,
    ) -> LocalBoxFuture<'static, spelter::Result<JsValue>>;
    fn call(
        &self,
        entrypoint: &str,
        name: String,
        arguments: String,
        builds: (Option<String>, Option<String>),
    ) -> LocalBoxFuture<'static, String>;
}

struct Ready<B> {
    given: Rc<B>,
    handlers: Handlers<B>,
}

fn thrown(error: impl std::fmt::Display) -> JsValue {
    ::worker::js_sys::Error::new(&error.to_string()).into()
}

fn missing<T>(kind: &str) -> LocalBoxFuture<'static, spelter::Result<T>> {
    let message = format!("this Worker has no {kind} handler");
    Box::pin(async move { Err(Error::msg(message)) })
}

impl<B: 'static> Dispatch for Ready<B> {
    fn fetch(&self, request: Request) -> LocalBoxFuture<'static, spelter::Result<Response>> {
        let Some(respond) = self.handlers.fetch.clone() else {
            return missing("HTTP");
        };
        let given = self.given.clone();
        Box::pin(async move { respond(&given, request).await })
    }

    fn queue(&self, key: &str, batch: Delivered) -> LocalBoxFuture<'static, spelter::Result<()>> {
        let Some((_, respond)) = self.handlers.queues.iter().find(|(k, _)| k == key).cloned()
        else {
            return missing(&format!("{key} queue"));
        };
        let given = self.given.clone();
        Box::pin(async move { respond(&given, batch).await })
    }

    fn scheduled(&self, tick: Tick) -> LocalBoxFuture<'static, spelter::Result<()>> {
        let Some(respond) = self.handlers.scheduled.clone() else {
            return missing("scheduled");
        };
        let given = self.given.clone();
        Box::pin(async move { respond(&given, tick).await })
    }

    fn start(
        &self,
        class: &str,
        state: State,
        build: Option<String>,
    ) -> LocalBoxFuture<'static, spelter::Result<Rc<dyn Running>>> {
        let Some((_, start)) = self.handlers.classes.iter().find(|(c, _)| c == class) else {
            return missing(&format!("{class} Durable Object"));
        };
        start(self.given.clone(), state, build)
    }

    fn workflow(
        &self,
        name: &str,
        event: JsValue,
        step: JsValue,
        non_retryable: Function,
    ) -> LocalBoxFuture<'static, spelter::Result<JsValue>> {
        let Some((_, run)) = self.handlers.workflows.iter().find(|(w, _)| w == name) else {
            return missing(&format!("{name} workflow"));
        };
        run(self.given.clone(), event, step, non_retryable)
    }

    fn call(
        &self,
        entrypoint: &str,
        name: String,
        arguments: String,
        (ours, theirs): (Option<String>, Option<String>),
    ) -> LocalBoxFuture<'static, String> {
        let mut entrypoints = self.handlers.entrypoints.iter();
        let answer = entrypoints.find(|(e, _)| e == entrypoint).map(|(_, a)| *a);
        let subject = super::rpc::subject(entrypoint);
        let given = self.given.clone();
        Box::pin(async move {
            let outcome = match answer {
                Some(answer) => answer(given.as_ref(), &name, &arguments).await,
                None => crate::calls::Outcome::Unknown,
            };
            let builds = (ours.as_deref(), theirs.as_deref());
            crate::calls::reply(&subject, &name, builds, outcome)
        })
    }
}

thread_local! {
    static STARTING: RefCell<Option<Env>> = const { RefCell::new(None) };
    static READY: RefCell<Option<Rc<dyn Dispatch>>> = RefCell::new(None);
}

pub(super) async fn install<B: Bindings<Worker>>(
    handlers: Handlers<B>,
    wiring: Arc<OnceLock<spelter::Result<Wired>>>,
) -> spelter::Result<()> {
    let env = STARTING
        .with(|starting| starting.borrow().clone())
        .ok_or_else(|| Error::msg("a Worker starts only from one of its events"))?;
    let wired = match wiring.get() {
        Some(Ok(wired)) => wired.clone(),
        Some(Err(error)) => return Err(Error::msg(error.to_string())),
        None => return Err(Error::msg("the Worker's bindings were not worked out")),
    };
    let given: B = spelter::connect::<Worker, B>(wired, &env).await?;
    let ready: Rc<dyn Dispatch> = Rc::new(Ready {
        given: Rc::new(given),
        handlers,
    });
    READY.with(|slot| *slot.borrow_mut() = Some(ready));
    Ok(())
}

fn text(env: &Env, name: &str) -> Option<String> {
    env.var(name).ok().map(|value| value.to_string())
}

fn queue_key(env: &Env, queue: &str) -> spelter::Result<String> {
    let handlers: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&text(env, crate::binding::QUEUES_VAR).unwrap_or_default())
            .map_err(|_| Error::msg("this Worker was not deployed as the consumer of any queue"))?;
    handlers
        .get(queue)
        .cloned()
        .ok_or_else(|| Error::msg(format!("this Worker has no handler for the queue {queue}")))
}

unsafe extern "C" {
    fn main(argc: i32, argv: *const *const u8) -> i32;
}

fn program() -> Option<&'static App> {
    if App::installed().is_none() {
        // SAFETY: rustc's `main` for this target takes no arguments it
        // reads and returns once the program's `main` has returned.
        unsafe { main(0, std::ptr::null()) };
    }
    App::installed()
}

async fn ready(env: &Env) -> spelter::Result<Rc<dyn Dispatch>> {
    if let Some(ready) = READY.with(|slot| slot.borrow().clone()) {
        return Ok(ready);
    }
    let app = program().ok_or_else(|| Error::msg("the program's main did not return an App"))?;
    let function = text(env, FUNCTION).unwrap_or_else(|| "Site".to_owned());
    let stage = text(env, STAGE).unwrap_or_else(|| "prod".to_owned());
    STARTING.with(|starting| *starting.borrow_mut() = Some(env.clone()));
    let started = app.serve_stage(&stage, &function).await;
    STARTING.with(|starting| *starting.borrow_mut() = None);
    started?;
    READY
        .with(|slot| slot.borrow().clone())
        .ok_or_else(|| Error::msg(format!("the program declares no Worker named {function:?}")))
}

fn failed(error: Error) -> ::worker::Error {
    ::worker::Error::RustError(error.to_string())
}

#[::worker::event(fetch)]
async fn fetch(
    request: ::worker::HttpRequest,
    env: Env,
    _: ::worker::Context,
) -> ::worker::Result<http::Response<Body>> {
    let ready = ready(&env).await.map_err(failed)?;
    let request = Request::from(request.map(Body::stream));
    let response = ready.fetch(request).await.map_err(failed)?;
    Ok(response.into_inner())
}

#[::worker::event(queue)]
async fn queue(
    batch: ::worker::MessageBatch<serde_json::Value>,
    env: Env,
    _: ::worker::Context,
) -> ::worker::Result<()> {
    let ready = ready(&env).await.map_err(failed)?;
    let batch = Delivered::new(batch);
    let key = queue_key(&env, &batch.queue).map_err(failed)?;
    ready.queue(&key, batch).await.map_err(failed)
}

/// Cloudflare records the [first `waitUntil` failure](https://developers.cloudflare.com/workers/runtime-apis/handlers/scheduled/#methods).
/// The [workers-rs scheduled wrapper](https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker-macros/src/event.rs#L185-L195) discards the handler's return value.
mod scheduled_export {
    use ::worker::js_sys::{Error as JsError, Promise};
    use ::worker::wasm_bindgen::JsValue;
    use ::worker::wasm_bindgen::prelude::wasm_bindgen;
    use ::worker::wasm_bindgen_futures::{JsFuture, future_to_promise};
    use ::worker::worker_sys::{ScheduleContext, ScheduledEvent};

    use super::{Env, Tick, ready};

    #[wasm_bindgen(
        wasm_bindgen = ::worker::wasm_bindgen,
        wasm_bindgen_futures = ::worker::wasm_bindgen_futures,
        js_sys = ::worker::js_sys
    )]
    pub async fn scheduled(
        event: ScheduledEvent,
        env: Env,
        ctx: ScheduleContext,
    ) -> Result<JsValue, JsValue> {
        let event = ::worker::ScheduledEvent::from(event);
        let run: Promise = future_to_promise(std::panic::AssertUnwindSafe(async move {
            let result = async {
                let ready = ready(&env).await?;
                ready.scheduled(Tick::from(event)).await
            };
            match result.await {
                Ok(()) => Ok(JsValue::UNDEFINED),
                Err(error) => {
                    let message = format!("the scheduled handler failed: {error}");
                    ::worker::console_error!("{message}");
                    Err(JsError::new(&message).into())
                }
            }
        }));
        ctx.wait_until(run.clone())?;
        JsFuture::from(run).await
    }
}

mod entrypoint_export {
    use ::worker::wasm_bindgen::JsValue;
    use ::worker::wasm_bindgen::prelude::wasm_bindgen;

    use super::{Env, ready, text, thrown};

    #[wasm_bindgen(
        wasm_bindgen = ::worker::wasm_bindgen,
        wasm_bindgen_futures = ::worker::wasm_bindgen_futures,
        js_sys = ::worker::js_sys
    )]
    pub async fn spelter_worker_call(
        entrypoint: String,
        env: Env,
        name: String,
        arguments: String,
        build: Option<String>,
    ) -> Result<String, JsValue> {
        let ready = ready(&env).await.map_err(thrown)?;
        let ours = text(&env, crate::binding::BUILD_VAR);
        Ok(ready
            .call(&entrypoint, name, arguments, (ours, build))
            .await)
    }
}

mod durable_export {
    use std::rc::Rc;

    use ::worker::js_sys::{Promise, Uint8Array};
    use ::worker::wasm_bindgen::JsValue;
    use ::worker::wasm_bindgen::prelude::wasm_bindgen;
    use ::worker::wasm_bindgen_futures::future_to_promise;
    use ::worker::worker_sys::{DurableObjectState, web_sys};
    use ::worker::{FromRequest, HttpRequest, IntoResponse};

    use super::{Body, Env, Request, Running, State, ready, thrown};
    use crate::durable::Message;

    /// One object of a class the Worker hosts, as JavaScript holds it.
    #[wasm_bindgen(wasm_bindgen = ::worker::wasm_bindgen)]
    pub struct SpelterObject(Rc<dyn Running>);

    fn promise(run: impl Future<Output = spelter::Result<JsValue>> + 'static) -> Promise {
        future_to_promise(async move { run.await.map_err(thrown) })
    }

    #[wasm_bindgen(
        wasm_bindgen = ::worker::wasm_bindgen,
        wasm_bindgen_futures = ::worker::wasm_bindgen_futures,
        js_sys = ::worker::js_sys
    )]
    pub async fn spelter_durable_start(
        class: String,
        state: DurableObjectState,
        env: Env,
    ) -> Result<SpelterObject, JsValue> {
        let ready = ready(&env).await.map_err(thrown)?;
        let build = super::text(&env, crate::binding::BUILD_VAR);
        let running = ready.start(&class, State::from(state), build).await;
        Ok(SpelterObject(running.map_err(thrown)?))
    }

    #[wasm_bindgen(wasm_bindgen = ::worker::wasm_bindgen)]
    impl SpelterObject {
        pub fn fetch(&self, request: web_sys::Request) -> Promise {
            let running = self.0.clone();
            promise(async move {
                let failed =
                    |error: Box<dyn std::error::Error>| spelter::Error::msg(error.to_string());
                let request = HttpRequest::from_raw(request).map_err(|e| failed(e.into()))?;
                let response = running.fetch(Request::from(request.map(Body::stream)));
                let response = response.await?.into_inner().into_raw();
                Ok(response.map_err(|e| failed(e.into()))?.into())
            })
        }

        pub fn alarm(&self) -> Promise {
            let running = self.0.clone();
            promise(async move { running.alarm().await.map(|()| JsValue::UNDEFINED) })
        }

        #[wasm_bindgen(js_name = webSocketMessage)]
        pub fn web_socket_message(&self, socket: web_sys::WebSocket, message: JsValue) -> Promise {
            let message = match message.as_string() {
                Some(text) => Message::String(text),
                None => Message::Binary(Uint8Array::new(&message).to_vec()),
            };
            let running = self.0.clone();
            promise(async move {
                let done = running.message(socket.into(), message).await;
                done.map(|()| JsValue::UNDEFINED)
            })
        }

        #[wasm_bindgen(js_name = webSocketClose)]
        pub fn web_socket_close(
            &self,
            socket: web_sys::WebSocket,
            code: usize,
            reason: String,
            clean: bool,
        ) -> Promise {
            let running = self.0.clone();
            promise(async move {
                let done = running.close(socket.into(), code, reason, clean).await;
                done.map(|()| JsValue::UNDEFINED)
            })
        }

        #[wasm_bindgen(js_name = spelterCall)]
        pub fn call(&self, name: String, arguments: String, build: Option<String>) -> Promise {
            let running = self.0.clone();
            promise(async move { Ok(running.call(name, arguments, build).await.into()) })
        }

        #[wasm_bindgen(js_name = webSocketError)]
        pub fn web_socket_error(&self, socket: web_sys::WebSocket, error: JsValue) -> Promise {
            let running = self.0.clone();
            let error = spelter::Error::from(::worker::Error::from(error));
            promise(async move {
                let done = running.error(socket.into(), error).await;
                done.map(|()| JsValue::UNDEFINED)
            })
        }
    }
}

mod workflow_export {
    use ::worker::js_sys::Function;
    use ::worker::wasm_bindgen::JsValue;
    use ::worker::wasm_bindgen::prelude::wasm_bindgen;

    use super::{Env, ready, thrown};

    #[wasm_bindgen(
        wasm_bindgen = ::worker::wasm_bindgen,
        wasm_bindgen_futures = ::worker::wasm_bindgen_futures,
        js_sys = ::worker::js_sys
    )]
    pub async fn spelter_workflow_run(
        name: String,
        env: Env,
        event: JsValue,
        step: JsValue,
        non_retryable: Function,
    ) -> Result<JsValue, JsValue> {
        let ready = ready(&env).await.map_err(thrown)?;
        let run = ready.workflow(&name, event, step, non_retryable);
        run.await.map_err(thrown)
    }
}
