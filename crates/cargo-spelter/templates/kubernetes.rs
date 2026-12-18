use axum::{Router, routing::get};
use spelter::prelude::*;
use spelter_kubernetes::{Deployment, Namespace, config_key};

config_key!(Greeting, "page", "greeting");

/// What the web server is given: one key of a ConfigMap.
#[derive(Bindings)]
struct Web {
    greeting: Greeting,
}

/// The routes. Spelter listens on port 8080, answers the readiness probe
/// and drains requests when the pod stops.
async fn serve(web: Web) -> Result<Router> {
    let greeting = web.greeting.value().to_owned();
    Ok(Router::new().route("/", get(async move || greeting)))
}

declare! {
    Site: Deployment<Web> = Deployment::new("web").handler(serve);
}

/// The stack, and inside each pod, the code of the workload it is.
fn main() -> App {
    Stack::new(env!("CARGO_PKG_NAME")).program(|cx| async move {
        // Nothing here holds data, so the stage's namespace goes with the
        // stage. A claim declared in it would keep both.
        let ns = Namespace::stage(&cx)?;
        let greeting = "Hello from __APP__!";
        ns.config_map("page", [("greeting", greeting)])?;
        ns.add(Site);
        Ok(())
    })
}
