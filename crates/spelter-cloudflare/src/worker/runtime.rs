//! The module's entry points. Cloudflare calls `fetch`, `queue` and
//! `scheduled`; the first call finds which Worker this is, connects what
//! it is given once, and every call runs that Worker's handler.
//!
//! The module is the program's binary. Its `main` returns the `App` and,
//! in this build, keeps it instead of serving a command line. wasm-bindgen
//! runs one start function per module and workers-rs already has one, so
//! the module calls `main` itself on its first event, and again after
//! Cloudflare resets a failed instance. Running the stack program then,
//! as the Worker named by the `SPELTER_FUNCTION` binding, declares
//! nothing and finds the handlers.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use spelter::futures::future::LocalBoxFuture;
use spelter::{App, Bindings, Error, Wired};

use super::{Body, Env, Handlers, Request, Response, Worker};
use crate::cron::Tick;
use crate::queues::Delivered;

/// Names the Worker this module serves, set by its provider. A module
/// without it is a site deployed by `Website`, whose Worker is `Site`.
const FUNCTION: &str = "SPELTER_FUNCTION";
const STAGE: &str = "SPELTER_STAGE";

trait Dispatch {
    fn fetch(&self, request: Request) -> LocalBoxFuture<'static, spelter::Result<Response>>;
    /// A batch for the handler whose key is `key`.
    fn queue(&self, key: &str, batch: Delivered) -> LocalBoxFuture<'static, spelter::Result<()>>;
    fn scheduled(&self, tick: Tick) -> LocalBoxFuture<'static, spelter::Result<()>>;
}

struct Ready<B> {
    given: Rc<B>,
    handlers: Handlers<B>,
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
}

thread_local! {
    /// The environment of the call that is starting the Worker.
    static STARTING: RefCell<Option<Env>> = const { RefCell::new(None) };
    static READY: RefCell<Option<Rc<dyn Dispatch>>> = RefCell::new(None);
}

/// Connect what the Worker `B` is given and keep its handlers for every
/// call after this one. The program calls this through `Resource::run`.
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

/// The key of the handler for batches from the queue `queue`, as the
/// provider recorded it in the Worker's variables.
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
    /// The program's `main`, as rustc exports it from the binary.
    fn main(argc: i32, argv: *const *const u8) -> i32;
}

/// The program, once its `main` has run.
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

/// Cloudflare records a scheduled run as failed when the first promise
/// handed to `waitUntil` rejects, and as a success otherwise. workers-rs's
/// own scheduled entry cannot fail, so this one hands the run to
/// `waitUntil` and rejects with the handler's error.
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
