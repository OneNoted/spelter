//! [Cloudflare Containers](https://developers.cloudflare.com/containers/): a Linux image that runs beside each object of a
//! Durable Object class.
//!
//! A class says in [`Object::CONTAINER`] what its container is and what it may
//! do, and drives it through a [`Container`]:
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::container::{Container, Image, Spec, Start};
//! use spelter_cloudflare::durable::{self, State};
//! use spelter_cloudflare::worker::{Request, Response};
//!
//! spelter::secret! {
//!     pub ApiKey = "API_KEY";
//! }
//!
//! #[derive(Bindings)]
//! pub struct WebDeps {
//!     key: SecretValue<ApiKey>,
//! }
//!
//! pub struct Echo {
//!     container: Container,
//! }
//!
//! impl durable::Object for Echo {
//!     const CLASS: &'static str = "Echo";
//!     const CONTAINER: Option<Spec> = Some(Spec::new(Image::rust("echo-server")).max_instances(3));
//!     type Given = WebDeps;
//!
//!     async fn start(state: State, _: &WebDeps) -> Result<Self> {
//!         Ok(Echo { container: Container::of::<Self>(&state)? })
//!     }
//!
//!     async fn fetch(&self, deps: &WebDeps, request: Request) -> Result<Response> {
//!         let start = Start::new().secret("API_KEY", &deps.key);
//!         self.container.start(start).await?;
//!         let server = self.container.port(8080)?;
//!         server.ready().await?;
//!         server.fetch(request).await
//!     }
//! }
//! ```
//!
//! A container starts with an empty disk each time and stops when its object
//! has been idle. It reaches no other machine unless the spec
//! [opens the internet](Spec::open_internet) to it.

use std::time::Duration;

use spelter::{Artifact, Error, SecretSource, SecretValue};
use wasm_bindgen::{JsCast, prelude::*};

use ::worker::js_sys::{Promise, futures::JsFuture};

use crate::durable::{Object, State};
use crate::worker::{Request, Response, Target};

/// What each container gets of a machine, as Cloudflare [names it](https://developers.cloudflare.com/containers/platform-details/limits/).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum InstanceType {
    /// 1/16 vCPU, 256 MiB of memory and 2 GB of disk.
    #[default]
    #[serde(rename = "lite")]
    Lite,
    /// 1/4 vCPU, 1 GiB of memory and 4 GB of disk.
    #[serde(rename = "basic")]
    Basic,
    /// 1/2 vCPU, 4 GiB of memory and 8 GB of disk.
    #[serde(rename = "standard-1")]
    Standard1,
    /// 1 vCPU, 6 GiB of memory and 12 GB of disk.
    #[serde(rename = "standard-2")]
    Standard2,
    /// 2 vCPU, 8 GiB of memory and 16 GB of disk.
    #[serde(rename = "standard-3")]
    Standard3,
    /// 4 vCPU, 12 GiB of memory and 20 GB of disk.
    #[serde(rename = "standard-4")]
    Standard4,
}

#[spelter::attrs]
pub struct ApplicationAttrs {
    pub id: String,
    pub name: String,
    /// What its containers run, or will when a rollout under way is through.
    pub image: String,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// What runs the containers of a Durable Object class. A Worker that hosts a
/// class with a container declares it; never declare it by hand.
///
/// A new image or instance type [rolls out](https://developers.cloudflare.com/containers/platform-details/rollouts/) to running containers after the
/// Worker's own code is live. The deploy says how far it is and waits up to
/// two minutes for it.
#[spelter::resource("Cloudflare.Container.Application", attrs = ApplicationAttrs, provider = crate::Cloudflare)]
pub struct Application {
    /// The Worker script that hosts the class.
    #[prop(required, immutable)]
    pub script: String,
    /// The Durable Object class.
    #[prop(required)]
    pub class: String,
    /// The digest of the image made of `executable`.
    #[prop(required)]
    pub image: String,
    /// A static executable for Linux on x86-64.
    #[prop(required)]
    pub executable: Artifact,
    /// `Lite` if omitted.
    pub instance: Option<InstanceType>,
    /// The most containers that run at once, 20 if omitted. Starting one more
    /// fails.
    pub max_instances: Option<u32>,
    /// Whether its containers may reach the internet.
    pub internet: bool,
}

/// Where a container's image comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Image {
    pub(crate) binary: &'static str,
}

impl Image {
    /// A binary of this workspace, built for Linux on x86-64 and alone in its
    /// image, but for the system's root certificates.
    pub const fn rust(binary: &'static str) -> Self {
        Image { binary }
    }
}

/// What the containers of a class are and may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    pub(crate) image: Image,
    pub(crate) instance: InstanceType,
    pub(crate) max_instances: u32,
    pub(crate) internet: bool,
    idle: Option<Duration>,
}

impl Spec {
    /// At most 20 [`Lite`](InstanceType::Lite) containers, which reach no
    /// other machine.
    pub const fn new(image: Image) -> Self {
        Spec {
            image,
            instance: InstanceType::Lite,
            max_instances: 20,
            internet: false,
            idle: None,
        }
    }

    pub const fn instance(mut self, instance: InstanceType) -> Self {
        self.instance = instance;
        self
    }

    /// The most containers that run at once. Starting one more fails.
    pub const fn max_instances(mut self, most: u32) -> Self {
        assert!(most > 0, "a class runs at least one container");
        self.max_instances = most;
        self
    }

    /// Lets the containers reach any host on the internet.
    pub const fn open_internet(mut self) -> Self {
        self.internet = true;
        self
    }

    /// How long a container [keeps running](https://developers.cloudflare.com/containers/api/durable-object-container/#setinactivitytimeout) after its object was last used, at
    /// most six hours. Without it Cloudflare stops the container soon after.
    pub const fn idle(mut self, time: Duration) -> Self {
        let seconds = time.as_secs();
        assert!(
            seconds > 0 && seconds <= 6 * 60 * 60,
            "a container idles for one second to six hours"
        );
        self.idle = Some(time);
        self
    }
}

/// What one container is started with.
#[derive(Clone, Default)]
pub struct Start {
    arguments: Vec<String>,
    env: Vec<(String, String)>,
}

impl Start {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs this command instead of the image's own.
    pub fn command<T: Into<String>>(mut self, words: impl IntoIterator<Item = T>) -> Self {
        self.arguments = words.into_iter().map(Into::into).collect();
        self
    }

    /// Sets an environment variable.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }

    /// Sets an environment variable to a secret the Worker is given. The
    /// container is the only place it goes.
    pub fn secret<S: SecretSource>(self, name: impl Into<String>, value: &SecretValue<S>) -> Self {
        self.env(name, value.expose())
    }
}

/// Without the values, which may be secret.
impl std::fmt::Debug for Start {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = self.env.iter().map(|(name, _)| name).collect();
        f.debug_struct("Start")
            .field("command", &self.arguments)
            .field("env", &names)
            .finish()
    }
}

#[wasm_bindgen]
extern "C" {
    type Raw;

    #[wasm_bindgen(method, getter)]
    fn running(this: &Raw) -> bool;

    #[wasm_bindgen(method, catch)]
    fn start(this: &Raw, options: &JsValue) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = setInactivityTimeout)]
    fn set_inactivity_timeout(this: &Raw, milliseconds: f64) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn monitor(this: &Raw) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn destroy(this: &Raw) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn signal(this: &Raw, number: i32) -> Result<(), JsValue>;
}

async fn settled(promise: Result<Promise, JsValue>) -> spelter::Result<()> {
    crate::js(JsFuture::from(crate::js(promise)?).await).map(drop)
}

/// What `start` takes: plain objects, since a container started with a `Map`
/// for its variables gets every one of them empty and no error.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Options<'a> {
    enable_internet: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    entrypoint: &'a Vec<String>,
    env: std::collections::BTreeMap<&'a str, &'a str>,
}

enum Runs {
    Live(Raw, ::worker::Container),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(std::rc::Rc<Stand>),
}

#[cfg(all(feature = "testing", not(spelter_function)))]
struct Stand {
    running: std::cell::Cell<bool>,
    answer: Box<dyn Fn(u16, Request) -> Answer>,
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Answer = spelter::futures::future::LocalBoxFuture<'static, spelter::Result<Response>>;

#[cfg(all(feature = "testing", not(spelter_function)))]
fn answering(answer: impl Fn(Request) -> Answer + 'static) -> Target {
    Target::Answering(std::sync::Arc::new(answer))
}

/// The container beside one object.
pub struct Container {
    runs: Runs,
    class: &'static str,
    spec: Spec,
}

impl Container {
    /// The container of the object `state` belongs to, as `C` declares it.
    pub fn of<C: Object>(state: &State) -> spelter::Result<Self> {
        let class = C::CLASS;
        let spec = C::CONTAINER.ok_or_else(|| {
            Error::invalid(format!(
                "the class {class} declares no container; say what it runs in its CONTAINER"
            ))
        })?;
        let container = state.container().ok_or_else(|| {
            Error::msg(format!(
                "the class {class} was given no container; without Docker, local development runs none"
            ))
        })?;
        let raw = AsRef::<JsValue>::as_ref(&container)
            .clone()
            .unchecked_into();
        Ok(Container {
            runs: Runs::Live(raw, container),
            class,
            spec,
        })
    }

    /// Whether it runs or is about to. It may not answer yet, see
    /// [`Port::ready`].
    pub fn running(&self) -> bool {
        match &self.runs {
            Runs::Live(raw, _) => raw.running(),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Runs::Answering(stand) => stand.running.get(),
        }
    }

    /// Starts it unless it runs already, with whatever it was started then.
    pub async fn start(&self, start: Start) -> spelter::Result<()> {
        // https://developers.cloudflare.com/containers/api/durable-object-container/#start
        if let Some((name, _)) =
            (start.env.iter()).find(|(name, value)| name.len() + value.len() > 16_000)
        {
            return Err(Error::invalid(format!(
                "the variable {name} is too long for a container of the class {}: a name and its value take at most 16,000 bytes",
                self.class
            )));
        }
        match &self.runs {
            Runs::Live(raw, _) => {
                if !raw.running() {
                    let options = Options {
                        enable_internet: self.spec.internet,
                        entrypoint: &start.arguments,
                        env: start
                            .env
                            .iter()
                            .map(|(name, value)| (&**name, &**value))
                            .collect(),
                    };
                    let plain = serde_wasm_bindgen::Serializer::json_compatible();
                    let options = serde::Serialize::serialize(&options, &plain)
                        .map_err(|error| Error::msg(error.to_string()))?;
                    crate::js(raw.start(&options))?;
                }
                if let Some(idle) = self.spec.idle {
                    settled(raw.set_inactivity_timeout(idle.as_millis() as f64)).await?;
                }
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Runs::Answering(stand) => stand.running.set(true),
        }
        Ok(())
    }

    /// A port it listens on.
    pub fn port(&self, number: u16) -> spelter::Result<Port<'_>> {
        let target = match &self.runs {
            Runs::Live(_, container) => Target::Live(container.get_tcp_port(number)?),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Runs::Answering(stand) => {
                let stand = stand.clone();
                answering(move |request| (stand.answer)(number, request))
            }
        };
        Ok(Port {
            container: self,
            number,
            target,
        })
    }

    /// Sends its main process a signal, such as 15 to ask it to stop.
    pub fn signal(&self, number: i32) -> spelter::Result<()> {
        match &self.runs {
            Runs::Live(raw, _) => crate::js(raw.signal(number)),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Runs::Answering(stand) => {
                stand.running.set(false);
                Ok(())
            }
        }
    }

    /// Waits until it stops. An exit code other than 0 is an error.
    pub async fn stopped(&self) -> spelter::Result<()> {
        match &self.runs {
            Runs::Live(raw, _) => settled(raw.monitor()).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Runs::Answering(_) => Ok(()),
        }
    }

    /// Stops it at once.
    pub async fn destroy(&self) -> spelter::Result<()> {
        match &self.runs {
            Runs::Live(raw, _) => settled(raw.destroy()).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Runs::Answering(stand) => {
                stand.running.set(false);
                Ok(())
            }
        }
    }

    /// A container for a native test that answers a request to any port with
    /// `answer` while it runs.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering<F, Fut>(answer: F) -> Self
    where
        F: Fn(u16, Request) -> Fut + 'static,
        Fut: Future<Output = spelter::Result<Response>> + 'static,
    {
        Container {
            runs: Runs::Answering(std::rc::Rc::new(Stand {
                running: Default::default(),
                answer: Box::new(move |port, request| Box::pin(answer(port, request))),
            })),
            class: "Answering",
            spec: Spec::new(Image::rust("answering")),
        }
    }
}

/// A port of a [`Container`].
pub struct Port<'a> {
    container: &'a Container,
    number: u16,
    target: Target,
}

impl Port<'_> {
    /// Sends `request`, which may name a path alone. The container gets it as
    /// plain HTTP from the Worker, whatever host it names.
    pub async fn fetch(&self, mut request: Request) -> spelter::Result<Response> {
        let (class, number) = (self.container.class, self.number);
        if !self.container.running() {
            return Err(Error::not_ready(format!(
                "the container of the class {class} does not run; start it before a request to its port {number}"
            )));
        }
        let path = request
            .uri()
            .path_and_query()
            .map_or("/", |path| path.as_str());
        let host = request.uri().host().unwrap_or("container.invalid");
        *request.uri_mut() = format!("http://{host}{path}").parse()?;
        self.target.fetch(request).await
    }

    /// Waits up to a minute until something answers HTTP here.
    pub async fn ready(&self) -> spelter::Result<()> {
        const PAUSE: Duration = Duration::from_millis(300);
        let (class, number) = (self.container.class, self.number);
        for _ in 0..200 {
            let mut request = Request::get("/");
            *request.method_mut() = http::Method::HEAD;
            match self.fetch(request).await {
                Ok(_) => return Ok(()),
                Err(error) if !self.container.running() => return Err(error),
                Err(_) => ::worker::Delay::from(PAUSE).await,
            }
        }
        Err(Error::not_ready(format!(
            "nothing answers on port {number} of the container of the class {class}"
        )))
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_reaches_a_started_container_by_path_or_url() {
        let container = Container::answering(|port, request: Request| async move {
            Ok(Response::ok(format!(
                "{port} {} {}",
                request.method(),
                request.uri()
            )))
        });
        let refused = container.port(8080).unwrap().fetch(Request::get("/")).await;
        assert_eq!(
            refused.unwrap_err().to_string(),
            "the container of the class Answering does not run; start it before a request to its port 8080"
        );
        container.start(Start::new()).await.unwrap();
        let port = container.port(8080).unwrap();
        port.ready().await.unwrap();
        for (asked, got) in [
            ("/count?a=1", "8080 GET http://container.invalid/count?a=1"),
            (
                "https://app.example.com/a",
                "8080 GET http://app.example.com/a",
            ),
        ] {
            let answer = port.fetch(Request::get(asked)).await.unwrap();
            assert_eq!(answer.text_body().await.unwrap(), got);
        }
        container.destroy().await.unwrap();
        assert!(!container.running());
    }

    #[tokio::test]
    async fn a_variable_is_never_shown_and_never_too_long() {
        let start = Start::new().command(["serve"]).env("API_KEY", "canary-key");
        assert_eq!(
            format!("{start:?}"),
            r#"Start { command: ["serve"], env: ["API_KEY"] }"#
        );
        let container = Container::answering(|_, _| async { Ok(Response::ok("")) });
        let long = start.env("LONG", "canary".repeat(4000));
        let refused = container.start(long).await.unwrap_err().to_string();
        assert!(
            refused.starts_with("the variable LONG is too long"),
            "{refused}"
        );
        assert!(!refused.contains("canary") && !container.running());
    }
}
