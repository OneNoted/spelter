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
        let container = Container::of::<Self>(&state)?;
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
    deps.echoes.named("one")?.fetch(request).await
}

fn main() -> App {
    Stack::new("worker-container")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(|cx| async move {
            cx.add(Worker::new("Front").handler(front).hosts::<Echo>());
            Ok(Outputs::default())
        })
}
