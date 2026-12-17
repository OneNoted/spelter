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
    pub RedirectService: Deployment<Redirect> = Deployment::new("redirect").serve(serve);
}

#[derive(Bindings)]
pub struct Redirect {
    database: Database<Reader>,
    cache: Cache,
    events: ClickSender,
}

async fn serve(redirect: Redirect) -> Result<Router> {
    Ok(Router::new()
        .route("/ready", get(ready))
        .route("/{slug}", get(follow))
        .with_state(Arc::new(redirect)))
}

async fn ready(State(state): State<Arc<Redirect>>) -> StatusCode {
    if state.database.is_closed() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

async fn follow(
    State(directory): State<Arc<Redirect>>,
    Path(slug): Path<String>,
) -> Result<Location, StatusCode> {
    let key = format!("link:{slug}");
    let mut cache = directory.cache.clone();
    let target = match cache.get::<_, Option<String>>(&key).await {
        Ok(Some(target)) => {
            println!("cache hit");
            target
        }
        _ => {
            let row = directory
                .database
                .query_opt("SELECT target FROM links WHERE slug = $1", &[&slug])
                .await
                .map_err(unavailable)?
                .ok_or(StatusCode::NOT_FOUND)?;
            let target: String = row.get(0);
            let _: redis::RedisResult<()> = cache.set_ex(&key, &target, 300).await;
            println!("cache miss");
            target
        }
    };
    let event: String = redis::cmd("XADD")
        .arg("clicks")
        .arg("*")
        .arg("slug")
        .arg(&slug)
        .query_async(&mut directory.events.clone())
        .await
        .map_err(unavailable)?;
    println!("click queued {event}");
    Ok(Location::temporary(&target))
}
