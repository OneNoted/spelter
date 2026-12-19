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

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let ns = Namespace::stage(&cx)?;
    ns.add(Postgres);
    ns.add(CacheServer);
    ns.add(EventStream);
    ns.add(Migrate);
    ns.add(RedirectService);
    ns.add(ManagementService);
    ns.add(AnalyticsWorker);
    ns.add(Cleanup);
    let gateway = ns.add(GatewayService);
    Ok(outputs! { namespace: ns.name(), service: gateway.name(), port: gateway.port() })
}

fn unavailable<E>(_: E) -> StatusCode {
    eprintln!("upstream unavailable");
    StatusCode::SERVICE_UNAVAILABLE
}
