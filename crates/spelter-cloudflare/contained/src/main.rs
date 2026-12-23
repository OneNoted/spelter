use std::time::Duration;

use spelter::prelude::*;
use spelter::{App, Outputs, Stack};
use spelter_cloudflare::container::{Container, Image, Spec, Start};
use spelter_cloudflare::durable::{self, Objects, State};
use spelter_cloudflare::worker::{Request, Response, Worker};

spelter::secret! {
    pub ApiKey = "CONTAINER_API_KEY";
}

#[derive(Bindings)]
pub struct FrontDeps {
    key: SecretValue<ApiKey>,
    echoes: Objects<Echo>,
    pages: Objects<Page>,
}

pub struct Page {
    container: Container,
}

impl durable::Object for Page {
    const CLASS: &'static str = "Page";
    const CONTAINER: Option<Spec> = Some(Spec::new(Image::dockerfile("page")).max_instances(1));
    type Given = FrontDeps;

    async fn start(state: State, _: &FrontDeps) -> Result<Self> {
        let container = state.container()?;
        Ok(Page { container })
    }

    async fn fetch(&self, _: &FrontDeps, request: Request) -> Result<Response> {
        self.container.start(Start::new()).await?;
        let server = self.container.port(8080)?;
        server.ready().await?;
        server.fetch(request).await
    }
}

pub struct Echo {
    container: Container,
}

impl durable::Object for Echo {
    const CLASS: &'static str = "Echo";
    const CONTAINER: Option<Spec> = Some(
        Spec::new(Image::rust("echo-server"))
            .max_instances(1)
            .idle(Duration::from_secs(60)),
    );
    type Given = FrontDeps;

    async fn start(state: State, _: &FrontDeps) -> Result<Self> {
        let container = state.container()?;
        Ok(Echo { container })
    }

    async fn fetch(&self, given: &FrontDeps, request: Request) -> Result<Response> {
        if request.path() == "/kill" {
            self.container.signal(9)?;
            let ended = self.container.stopped().await;
            return Ok(Response::ok(format!("{ended:?}")));
        }
        let mut start = Start::new()
            .env("GREETING", "hello")
            .secret("API_KEY", &given.key);
        if request.path() == "/broken" {
            start = start.command(["/nothing"]);
        }
        self.container.start(start).await?;
        let server = self.container.port(8080)?;
        if let Err(error) = server.ready().await {
            return Ok(Response::ok(error.to_string()));
        }
        server.fetch(request).await
    }
}

async fn front(deps: &FrontDeps, request: Request) -> Result<Response> {
    if request.path() == "/index.html" {
        return deps.pages.named("one")?.fetch(request).await;
    }
    deps.echoes.named("one")?.fetch(request).await
}

fn main() -> App {
    Stack::new("worker-container")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(|cx| async move {
            cx.add(
                Worker::new("Front")
                    .handler(front)
                    .hosts::<Echo>()
                    .hosts::<Page>(),
            );
            Ok(Outputs::default())
        })
}
