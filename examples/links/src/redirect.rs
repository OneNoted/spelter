use std::sync::Arc;

use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    response::Redirect as Location,
    routing::get,
};
use redis::AsyncCommands;
use spelter::{Bindings, Result};
use spelter_kubernetes::Deployment;

use crate::{
    database::{Database, Reader},
    storage::{Cache, ClickSender},
    unavailable,
};

spelter::declare! {
    /// Follows a short link and queues the click.
    pub RedirectService: Deployment<Redirect> = Deployment::new("redirect").handler(serve);
}

/// What the service is given: a database login that may only read, the
/// cache, and the right to queue clicks. Nothing else reaches its pod.
#[derive(Bindings)]
pub struct Redirect {
    database: Database<Reader>,
    cache: Cache,
    clicks: ClickSender,
}

async fn serve(redirect: Redirect) -> Result<Router> {
    Ok(Router::new()
        .route("/ready", get(ready))
        .route("/{slug}", get(follow))
        .with_state(Arc::new(redirect)))
}

async fn follow(
    State(redirect): State<Arc<Redirect>>,
    Path(slug): Path<String>,
) -> Result<Location, StatusCode> {
    let target = redirect.target(&slug).await?;
    redirect.queue(&slug).await?;
    Ok(Location::temporary(&target))
}

async fn ready(State(redirect): State<Arc<Redirect>>) -> StatusCode {
    if redirect.database.is_closed() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

impl Redirect {
    /// Where `slug` leads: from the cache, otherwise from the database,
    /// which the cache then keeps for five minutes.
    async fn target(&self, slug: &str) -> Result<String, StatusCode> {
        let key = format!("link:{slug}");
        let mut cache = self.cache.clone();
        if let Ok(Some(target)) = cache.get::<_, Option<String>>(&key).await {
            println!("cache hit");
            return Ok(target);
        }
        let row = self
            .database
            .query_opt("SELECT target FROM links WHERE slug = $1", &[&slug])
            .await
            .map_err(unavailable)?
            .ok_or(StatusCode::NOT_FOUND)?;
        let target: String = row.get(0);
        let _: redis::RedisResult<()> = cache.set_ex(&key, &target, 300).await;
        println!("cache miss");
        Ok(target)
    }

    /// Queue a click on `slug` for analytics. A click that cannot be
    /// queued fails the redirect, so no visit goes uncounted.
    async fn queue(&self, slug: &str) -> Result<(), StatusCode> {
        let event: String = redis::cmd("XADD")
            .arg("clicks")
            .arg("*")
            .arg("slug")
            .arg(slug)
            .query_async(&mut self.clicks.clone())
            .await
            .map_err(unavailable)?;
        println!("click queued {event}");
        Ok(())
    }
}
