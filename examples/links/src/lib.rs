//! The dependency list on each application type is used twice. Spelter
//! supplies its Kubernetes wiring, and the same type connects at startup.
use axum::{Router, http::StatusCode};
use spelter::Result;

pub use analytics::Analytics;
pub use database::{Cleanup, Migration};
pub use gateway::Gateway;
pub use management::Management;
pub use redirect::Redirect;

mod analytics;
mod database;
mod gateway;
mod management;
mod redirect;
mod storage;

const READY: &str = "/ready";

/// The database and caches use disposable pod storage. For durable stages
/// supply managed services and existing Secret keys.
#[cfg(feature = "deploy")]
pub async fn stack(cx: spelter::Scope) -> Result<spelter::Outputs> {
    use spelter_kubernetes::{Namespace, RustImage};

    let image = RustImage::new("links").linker("rust-lld").build(&cx)?;
    let ns = Namespace::stage(&cx)?;
    database::deploy(&ns)?;
    storage::deploy(&ns)?;

    let migration = ns.deploy(image.job::<Migration>())?;
    ns.deploy(image.deployment::<Management>().after(&migration))?;
    ns.deploy(image.deployment::<Redirect>().after(&migration))?;
    ns.deploy(image.deployment::<Analytics>().after(&migration))?;
    ns.deploy(image.cron_job::<Cleanup>("0 3 * * *").after(&migration))?;
    let gateway = ns.deploy(image.deployment::<Gateway>())?;
    Ok(spelter::outputs! { namespace: ns.name(), service: gateway.name(), port: gateway.port() })
}

async fn listen(port: u16, routes: Router) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    axum::serve(listener, routes)
        .with_graceful_shutdown(spelter_kubernetes::shutdown())
        .await?;
    Ok(())
}

fn unavailable<E>(_: E) -> StatusCode {
    eprintln!("upstream unavailable");
    StatusCode::SERVICE_UNAVAILABLE
}
