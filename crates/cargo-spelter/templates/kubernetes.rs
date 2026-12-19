use axum::{Router, routing::get};
use spelter::prelude::*;
use spelter_kubernetes::{Deployment, Namespace, config_key};

config_key!(Greeting, "page", "greeting");

#[derive(Bindings)]
struct Web {
    greeting: Greeting,
}

async fn serve(web: Web) -> Result<Router> {
    let greeting = web.greeting.value().to_owned();
    Ok(Router::new().route("/", get(async move || greeting)))
}

declare! {
    Site: Deployment<Web> = Deployment::new("web").handler(serve);
}

fn main() -> App {
    Stack::new(env!("CARGO_PKG_NAME")).program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        let greeting = "Hello from __APP__!";
        ns.config_map("page", [("greeting", greeting)])?;
        ns.add(Site);
        Ok(())
    })
}
