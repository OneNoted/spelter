//! Links, a URL shortener on Kubernetes. A gateway routes to two HTTP
//! services. Each click goes through a Redis stream to an analytics worker,
//! and a nightly job expires old clicks.
//!
//! Each workload is declared beside its handler, and what a handler is
//! given is a struct of bindings: Spelter grants each field when it
//! deploys and connects it in the pod.
use axum::http::StatusCode;
use spelter::{Outputs, Result, Scope, outputs};
use spelter_kubernetes::Namespace;

pub use analytics::AnalyticsWorker;
pub use database::{Cleanup, Migrate, Postgres};
pub use gateway::GatewayService;
pub use management::ManagementService;
pub use redirect::RedirectService;
pub use storage::{CacheServer, EventStream};

mod analytics;
mod database;
mod gateway;
mod management;
mod redirect;
mod storage;

/// A namespace per stage and everything that runs in it. The database and
/// caches use disposable pod storage. For durable stages supply managed
/// services and existing Secret keys.
pub async fn stack(cx: Scope) -> Result<Outputs> {
    // Demo data in pod storage: the stage's namespace, and everything in
    // it, goes with the stage instead of being retained.
    let ns = Namespace::stage(&cx)?.destroy();
    ns.add(Postgres)?;
    ns.add(CacheServer)?;
    ns.add(EventStream)?;
    ns.add(Migrate)?;
    ns.add(RedirectService)?;
    ns.add(ManagementService)?;
    ns.add(AnalyticsWorker)?;
    ns.add(Cleanup)?;
    let gateway = ns.add(GatewayService)?;
    Ok(outputs! { namespace: ns.name(), service: gateway.name(), port: gateway.port() })
}

fn unavailable<E>(_: E) -> StatusCode {
    eprintln!("upstream unavailable");
    StatusCode::SERVICE_UNAVAILABLE
}
