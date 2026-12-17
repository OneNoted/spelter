use axum::{Router, routing::get};
use spelter::{Bindings, Result};
use spelter_kubernetes::{Server, config_key};

config_key!(Greeting, "page", "greeting");

#[derive(Bindings)]
struct Web {
    greeting: Greeting,
}

impl Server for Web {
    const SERVICE: &'static str = "web";
    const PORT: u16 = 8080;

    async fn serve(self) -> Result<()> {
        let message = self.greeting.value().to_owned();
        let routes = Router::new().route("/", get(async move || message));
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", Self::PORT)).await?;
        axum::serve(listener, routes)
            .with_graceful_shutdown(spelter_kubernetes::shutdown())
            .await?;
        Ok(())
    }
}

#[cfg(feature = "deploy")]
fn main() -> spelter::App {
    use spelter_kubernetes::{Namespace, RustImage};

    const APP: &str = env!("CARGO_PKG_NAME");
    spelter::Stack::new(APP).program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        let image = RustImage::new(APP)
            .no_default_features()
            .linker("rust-lld")
            .build(&cx)?;
        let greeting = "Hello from __APP__!";
        ns.config_map("page", [("greeting", greeting)])?;
        ns.deploy(image.deployment::<Web>())?;
        Ok(())
    })
}

#[cfg(not(feature = "deploy"))]
#[tokio::main]
async fn main() -> Result<()> {
    spelter_kubernetes::dispatch!(Web).await
}
