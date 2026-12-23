//! Cloudflare Workers in a Spelter program.
//!
//! A Worker is a resource built from handlers, like a Lambda function. Its
//! handlers are plain `async fn`s, what it is given is a struct of
//! capabilities, and each capability is one field: the binding the Worker
//! gets and the client its code uses. The provider creates what the
//! capabilities name, from KV namespaces to Vectorize indexes.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{kv, queues, worker::{Request, Response, Worker}};
//!
//! #[derive(serde::Serialize, serde::Deserialize)]
//! pub struct Change { key: String }
//!
//! spelter::declare! {
//!     pub Notes: kv::Namespace = kv::Namespace::new("Notes");
//!     pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
//!     pub Api: Worker<ApiDeps> = Worker::new("Api").handler(fetch).handler(consume);
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     notes: kv::Store<Notes>,
//!     changes: queues::Send<Changes>,
//! }
//!
//! async fn fetch(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     let key = request.path().trim_start_matches('/').to_owned();
//!     deps.notes.put(&key, request.text().await?).await?;
//!     deps.changes.send(&Change { key }).await?;
//!     Ok(Response::ok("saved"))
//! }
//!
//! async fn consume(deps: &ApiDeps, batch: queues::Batch<Changes>) -> Result<()> {
//!     for message in batch.messages() {
//!         spelter_cloudflare::log!("{} changed", message?.body.key);
//!     }
//!     Ok(())
//! }
//!
//! pub async fn stack(cx: Scope) -> Result<Outputs> {
//!     let api = cx.add(Api);
//!     Ok(outputs! { api: api.name })
//! }
//!
//! fn main() -> App {
//!     Stack::new("edge-notes").program(stack)
//! }
//! ```
//!
//! `cargo spelter dev` runs the stack's Workers in local Wrangler, with
//! local stand-ins for what they are given. `cargo spelter deploy`
//! creates the resources and uploads the Workers. The same `main` is the
//! deployer and, built to WebAssembly, every Worker.

extern crate self as spelter_cloudflare;

pub mod ai;
pub mod analytics;
pub mod assets;
mod binding;
pub mod browser;
mod calls;
pub mod container;
pub mod cron;
pub use spelter_cloudflare_macros::cron;
pub mod d1;
pub mod durable;
pub mod flags;
pub mod hyperdrive;
pub mod identity;
pub mod images;
pub mod kv;
pub mod loader;
pub mod media;
pub mod mtls;
pub mod private;
pub mod queues;
pub mod r2;
pub mod ratelimit;
mod refusal;
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub use refusal::message as binding_error;
pub mod secrets_store;
mod sql;
mod stream;
pub mod tail;
pub mod tunnel;
pub mod turnstile;
mod values;
pub mod vectorize;
pub mod version;
pub mod worker;
pub mod workflows;

pub use binding::{
    After, Allow, Allowed, Binding, Delivery, RateLimit, binding_name_of, declared_name,
};

#[cfg(not(spelter_function))]
mod build;
#[cfg(not(spelter_function))]
mod contract;
#[cfg(not(spelter_function))]
mod dev;
#[cfg(not(spelter_function))]
mod local;
#[cfg(not(spelter_function))]
mod providers;
#[cfg(not(spelter_function))]
mod remote;
#[cfg(not(spelter_function))]
pub use remote::*;

/// The rule a [`Website`]'s Worker keeps: a release of the site carries
/// everything it is given. A release holds plain variables and the Workers AI
/// binding, so `Var`, `ai::Run` and structs made only of them keep it. A secret
/// or anything a provider creates does not, and a site given one does not
/// compile; declare a Worker in a stack for those.
pub struct CarriedByARelease;

impl<V: spelter::Variable> spelter::Keeps<CarriedByARelease> for spelter::Var<V> {}

/// The provider of every resource here. A Worker module carries only its name.
#[cfg(spelter_function)]
#[derive(Clone, Default)]
pub struct Cloudflare;

#[cfg(spelter_function)]
mod website;
#[cfg(spelter_function)]
pub use website::{BrowserWasm, Website, WorkerBuild};

/// Write a line to the Worker's log, formatted like `format!`.
///
/// On Cloudflare the line is a [custom log entry](https://developers.cloudflare.com/workers/observability/logs/workers-logs/#custom-logs). In local Wrangler
/// it goes to the terminal, and in a native test to standard error.
/// [`println!` does nothing on this Wasm target](https://doc.rust-lang.org/rustc/platform-support/wasm32-unknown-unknown.html#wasm32-unknown-unknown).
///
/// ```
/// spelter_cloudflare::log!("{} changed", "shopping");
/// ```
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::__log(&::std::format!($($arg)*))
    };
}

#[doc(hidden)]
pub fn __log(line: &str) {
    #[cfg(target_arch = "wasm32")]
    ::worker::console_log!("{line}");
    #[cfg(not(target_arch = "wasm32"))]
    eprintln!("{line}");
}

pub(crate) fn js<T>(result: Result<T, wasm_bindgen::JsValue>) -> spelter::Result<T> {
    result.map_err(|error| ::worker::Error::from(error).into())
}

#[cfg(not(spelter_function))]
spelter::manages!(
    Cloudflare: worker::Worker<()>,
    kv::Namespace,
    queues::Queue<()>,
    queues::Consumer,
    r2::Bucket,
    d1::Database,
    vectorize::Index,
    ai::SearchInstance,
    secrets_store::Secret,
    secrets_store::Store,
    secrets_store::ManagedSecret,
    turnstile::Widget,
    mtls::Certificate,
    hyperdrive::Config,
    tunnel::Tunnel,
    tunnel::Ingress,
    private::Service,
    private::Postgres,
    workflows::Subscription,
    flags::App,
    flags::Flag<(), ()>,
    worker::Domain,
    identity::Identity,
    container::Application,
    remote::WorkerScript,
    remote::CustomDomain
);

spelter::__listed!(worker::Worker<()>);
