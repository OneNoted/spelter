//! [Cloudflare Containers](https://developers.cloudflare.com/containers/): a Linux image that runs beside each object of a
//! Durable Object class.
//!
//! A class says in [`Object::CONTAINER`] what its container is and what it may
//! do, and drives it through the [`Container`] its state gives it:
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
//!         Ok(Echo { container: state.container()? })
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

use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use spelter::{Artifact, Error, Secret, SecretSource, SecretValue};
use wasm_bindgen::{JsCast, prelude::*};

use ::worker::js_sys::{Promise, futures::JsFuture};

use crate::durable::Object;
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
    /// `None` for a size that is none of Cloudflare's names.
    pub instance: Option<InstanceType>,
    pub max_instances: Option<u32>,
    /// Whether its last rollout opened the internet to its containers. `None`
    /// before the first, after one that was given up, or in local development.
    pub internet: Option<bool>,
    /// The namespace of its class, `None` once that is gone, as when its
    /// Worker was deleted, or in local development.
    pub namespace_id: Option<String>,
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
    /// The Worker's [owner tag](crate::worker::WorkerAttrs::owner), which is
    /// new when the Worker was made again.
    pub owner: Option<String>,
    #[prop(required)]
    pub image: ImageSource,
    /// The digest of what a build sees of a [`Directory`](ImageSource::Directory).
    /// A file in it can hold a secret, so neither the plan nor the state shows
    /// it.
    pub files: Option<Secret<String>>,
    /// `Lite` if omitted.
    pub instance: Option<InstanceType>,
    /// The most containers that run at once, 20 if omitted. Starting one more
    /// fails.
    pub max_instances: Option<u32>,
    /// Whether its containers may reach the internet.
    pub internet: bool,
}

/// What the image of an [`Application`] is made of.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageSource {
    /// A static executable for Linux on x86-64, and the digest of the image
    /// made of it.
    Executable {
        digest: String,
        executable: Artifact,
    },
    /// An image in a registry, by its full name and digest.
    Reference(String),
    /// A directory with a Dockerfile, relative to the package. It goes with the
    /// digest of its files, so only [`Image::dockerfile`] makes one.
    #[non_exhaustive]
    Directory { path: String },
}

/// Where a container's image comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Image(#[cfg_attr(spelter_function, allow(dead_code))] Source);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(spelter_function, allow(dead_code))]
enum Source {
    Rust(&'static str, Option<&'static str>),
    Registry(&'static str),
    Dockerfile(&'static str),
}

impl Image {
    /// A binary of this workspace, built for Linux on x86-64 and alone in its
    /// image, but for the system's root certificates.
    pub const fn rust(binary: &'static str) -> Self {
        Image(Source::Rust(binary, None))
    }

    /// The package of the workspace that has the binary of
    /// [`Image::rust`], which needs it where several have one of that name.
    pub const fn package(self, name: &'static str) -> Self {
        match self.0 {
            Source::Rust(binary, _) => Image(Source::Rust(binary, Some(name))),
            _ => panic!("only Image::rust is built from a package"),
        }
    }

    /// Built from the Dockerfile in `directory`, relative to the package, for
    /// Linux on x86-64, by the Docker or Podman of the machine that deploys.
    /// The build sees what a `.dockerignore` there leaves in.
    ///
    /// The deploy builds it when one of those files changed, and keeps the
    /// image it has when none did, whatever a `FROM` or `RUN` would download
    /// by then.
    pub const fn dockerfile(directory: &'static str) -> Self {
        Image(Source::Dockerfile(directory))
    }

    /// An image in [a registry Cloudflare pulls from](https://developers.cloudflare.com/containers/platform-details/image-management/#use-pre-built-container-images), by its full name and
    /// digest: `docker.io/library/nginx@sha256:…`. A tag alone does not
    /// compile, since what it names can change without a deploy.
    ///
    /// A private one needs `wrangler containers registries configure` once.
    pub const fn registry(reference: &'static str) -> Self {
        assert!(
            pinned(reference.as_bytes()),
            "name the image with its registry and digest, such as docker.io/library/nginx@sha256:<64 hex digits>"
        );
        Image(Source::Registry(reference))
    }
}

/// A host with a dot or a port, a path without an empty part, and a digest.
const fn pinned(reference: &[u8]) -> bool {
    const MARK: &[u8] = b"@sha256:";
    let Some(name) = reference.len().checked_sub(MARK.len() + 64) else {
        return false;
    };
    let (mut at, mut last, mut host, mut path) = (0, b'/', false, false);
    while at < reference.len() {
        let byte = reference[at];
        let fine = if at < name {
            let empty = last == b'/' && matches!(byte, b'/' | b':');
            path |= byte == b'/';
            host |= !path && matches!(byte, b'.' | b':');
            last = byte;
            byte.is_ascii_graphic() && byte != b'@' && !empty
        } else if at < name + MARK.len() {
            byte == MARK[at - name]
        } else {
            matches!(byte, b'0'..=b'9' | b'a'..=b'f')
        };
        if !fine {
            return false;
        }
        at += 1;
    }
    host && path && last != b'/'
}

/// What the containers of a class are and may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    #[cfg_attr(spelter_function, allow(dead_code))]
    image: Image,
    #[cfg_attr(spelter_function, allow(dead_code))]
    instance: InstanceType,
    #[cfg_attr(spelter_function, allow(dead_code))]
    max_instances: u32,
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

/// Before the path of the directory, in the name of the secret that is the
/// digest of what a build sees of it.
#[cfg(not(spelter_function))]
const FILES: &str = "files of ";

#[cfg(not(spelter_function))]
spelter::__inventory::submit! {
    spelter::Computed {
        prefix: FILES,
        read: |path| {
            let seen = spelter_image::Context::read(&directory(path)?, &crate::local::root())?;
            seen.digest().map(Secret::new)
        },
    }
}

/// Where the directory of a Dockerfile is, which has to be in the workspace of
/// the package: the path can come from a document of someone else's.
#[cfg(not(spelter_function))]
pub(crate) fn directory(path: &str) -> spelter::Result<std::path::PathBuf> {
    let package = crate::local::package().canonicalize()?;
    let mut above = package.ancestors();
    let workspace = above.find(|above| above.join("Cargo.lock").is_file());
    let inside = |found: &std::path::PathBuf| found.starts_with(workspace.unwrap_or(&package));
    let relative = !std::path::Path::new(path).is_absolute();
    let found = package.join(path).canonicalize().ok();
    found.filter(|found| relative && inside(found)).ok_or_else(|| {
        Error::invalid(format!(
            "{path:?} is no directory in this workspace. Name the directory of a Dockerfile by its path from the package"
        ))
    })
}

#[cfg(not(spelter_function))]
impl Spec {
    pub(crate) fn application(
        &self,
        worker: &str,
        (script, owner): (&spelter::Output<String>, &spelter::Output<String>),
        class: &str,
        previous: Option<&str>,
    ) -> Application {
        use spelter::ResourceExt;
        let id = |class: &str| format!("{worker}{class}Container");
        let (image, files): (spelter::Input<ImageSource>, _) = match self.image.0 {
            Source::Rust(name, package) => {
                let build = build::Build { name, package };
                (spelter::Output::shared(build).into(), None)
            }
            Source::Registry(name) => (ImageSource::Reference(name.to_owned()).into(), None),
            Source::Dockerfile(path) => {
                let directory = ImageSource::Directory {
                    path: path.to_owned(),
                };
                let files = spelter::Input::computed(format!("{FILES}{path}"));
                (directory.into(), Some(files))
            }
        };
        let application = Application::new(id(class), script, class, image);
        let application = match files {
            Some(files) => application.files(files),
            None => application,
        };
        let application = application
            .owner(owner)
            .instance(self.instance)
            .max_instances(self.max_instances)
            .internet(self.internet);
        match previous {
            Some(previous) => application.renamed_from(id(previous)),
            None => application,
        }
    }
}

/// Where an image keeps the executable.
#[cfg(not(spelter_function))]
pub(crate) const EXECUTABLE: (spelter_image::Runs, &str) = (spelter_image::Runs::Command, "/app");

#[cfg(all(test, not(spelter_function)))]
pub(crate) use build::PREBUILT;

#[cfg(not(spelter_function))]
mod build {
    use std::path::{Path, PathBuf};

    use spelter::{Artifact, Error, Result};
    use spelter_image::{Architecture, Binary, Image};

    use super::{EXECUTABLE, ImageSource};

    #[derive(PartialEq, Eq)]
    pub(crate) struct Build {
        pub name: &'static str,
        pub package: Option<&'static str>,
    }

    impl Build {
        pub(crate) fn binary(&self, local: bool) -> Binary<'static> {
            Binary {
                name: self.name,
                package: self.package,
                architecture: Architecture::Amd64,
                release: !local,
                default_features: true,
                features: &[],
                linker: None,
                c_compiler: None,
                directory: "spelter/containers",
            }
        }
    }

    impl spelter::Computation for Build {
        type Output = ImageSource;

        async fn run(&self) -> Result<ImageSource> {
            let local = crate::build::LOCAL
                .try_with(|local| *local)
                .unwrap_or(false);
            #[cfg(test)]
            if let Ok(binary) = PREBUILT.try_with(Clone::clone) {
                return keep(&binary, local);
            }
            let choose = "CC_x86_64_unknown_linux_musl and CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER in the environment";
            let path = self.binary(local).build(choose).await?;
            tokio::task::spawn_blocking(move || keep(&path, local)).await?
        }
    }

    #[cfg(test)]
    tokio::task_local! {
        pub(crate) static PREBUILT: PathBuf;
    }

    /// Keeps the executable apart from what Cargo builds next and, for local
    /// Wrangler, a Dockerfile beside it that makes the same image.
    fn keep(binary: &Path, local: bool) -> Result<ImageSource> {
        let bytes = std::fs::read(binary)?;
        spelter_image::inspect(&bytes, Architecture::Amd64)?;
        let image = Image::pack(&bytes, EXECUTABLE, None, Architecture::Amd64, !local)?;
        let kept: PathBuf = std::path::absolute(crate::local::root())?
            .join("containers")
            .join(image.digest());
        std::fs::create_dir_all(&kept)?;
        let mut files = vec![("app", bytes)];
        if local {
            files.push(("layer.tar", image.blobs[1].bytes()?));
            files.push(("Dockerfile", image.dockerfile("layer.tar")?.into_bytes()));
        }
        for (name, bytes) in files {
            let mut file = tempfile::NamedTempFile::new_in(&kept)?;
            std::io::Write::write_all(&mut file, &bytes)?;
            file.persist(kept.join(name))
                .map_err(|error| Error::from(error.error))?;
        }
        Ok(ImageSource::Executable {
            digest: image.manifest.digest,
            executable: Artifact::from_path(kept.join("app"))?,
        })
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

    /// Runs this instead of the image's own command. Where an image has an
    /// `ENTRYPOINT`, Cloudflare runs this in its place too, and local Wrangler
    /// gives it these as arguments.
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

fn end(ended: spelter::Result<()>) -> String {
    match ended {
        Ok(()) => {
            "it exited with code 0, which Cloudflare also says when its image has no such command"
                .to_owned()
        }
        Err(error) => error.to_string(),
    }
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
    Answering(Rc<Stand>),
}

#[cfg(all(feature = "testing", not(spelter_function)))]
struct Stand {
    running: std::cell::Cell<bool>,
    answer: Box<dyn Fn(u16, Request) -> Answer>,
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Answer = spelter::futures::future::LocalBoxFuture<'static, spelter::Result<Response>>;

#[cfg(all(feature = "testing", not(spelter_function)))]
pub(crate) fn answering(answer: impl Fn(Request) -> Answer + 'static) -> Target {
    Target::Answering(std::sync::Arc::new(answer))
}

/// What an object may do with its container: what its class declares, but for
/// the internet, which is open only where the deploy uploaded it so.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Declared {
    class: &'static str,
    spec: Option<Spec>,
    online: bool,
}

impl Declared {
    pub(crate) fn of<C: Object>(online: Option<&str>) -> Self {
        let online = online.and_then(|all| serde_json::from_str::<Vec<String>>(all).ok());
        Declared {
            class: C::CLASS,
            spec: C::CONTAINER,
            online: online.is_some_and(|all| all.iter().any(|class| class == C::CLASS)),
        }
    }

    pub(crate) fn class(&self) -> &'static str {
        self.class
    }

    fn options<'a>(&self, start: &'a Start) -> Options<'a> {
        let env = start.env.iter().map(|(name, value)| (&**name, &**value));
        Options {
            enable_internet: self.online,
            entrypoint: &start.arguments,
            env: env.collect(),
        }
    }
}

/// The container beside one object, from [`State::container`](crate::durable::State::container).
pub struct Container {
    runs: Runs,
    /// What Cloudflare said of the end of the container started last. Each
    /// has a cell of its own, since word of an end can come after a new start.
    ended: RefCell<Option<Rc<OnceCell<String>>>>,
    declared: Declared,
}

impl Container {
    pub(crate) fn new(
        declared: Declared,
        container: Option<::worker::Container>,
    ) -> spelter::Result<Self> {
        let class = declared.class;
        if declared.spec.is_none() {
            return Err(Error::invalid(format!(
                "the class {class} declares no container; say what it runs in its CONTAINER"
            )));
        }
        let container = container.ok_or_else(|| {
            Error::msg(format!(
                "the class {class} was given no container; without Docker, local development runs none"
            ))
        })?;
        let raw = AsRef::<JsValue>::as_ref(&container)
            .clone()
            .unchecked_into();
        Ok(Container {
            runs: Runs::Live(raw, container),
            ended: RefCell::default(),
            declared,
        })
    }

    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub(crate) fn untested(declared: Declared) -> spelter::Result<Self> {
        if declared.spec.is_none() {
            return Container::new(declared, None);
        }
        Err(Error::invalid(format!(
            "Objects::running starts no container for the class {}: hand the code that uses one a Container::answering instead",
            declared.class
        )))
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
                self.declared.class
            )));
        }
        match &self.runs {
            Runs::Live(raw, _) => {
                if !raw.running() {
                    let plain = serde_wasm_bindgen::Serializer::json_compatible();
                    let options =
                        serde::Serialize::serialize(&self.declared.options(&start), &plain)
                            .map_err(|error| Error::msg(error.to_string()))?;
                    crate::js(raw.start(&options))?;
                    // A container that cannot start says so only here.
                    // https://github.com/cloudflare/containers/blob/main/src/lib/container.ts
                    let monitor = raw.monitor();
                    let ended = self.started();
                    ::worker::wasm_bindgen_futures::spawn_local(async move {
                        let _ = ended.set(end(settled(monitor).await));
                    });
                }
                if let Some(idle) = self.declared.spec.and_then(|spec| spec.idle) {
                    settled(raw.set_inactivity_timeout(idle.as_millis() as f64)).await?;
                }
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Runs::Answering(stand) => stand.running.set(true),
        }
        Ok(())
    }

    fn started(&self) -> Rc<OnceCell<String>> {
        let ended = Rc::default();
        self.ended.replace(Some(Rc::clone(&ended)));
        ended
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
            runs: Runs::Answering(Rc::new(Stand {
                running: Default::default(),
                answer: Box::new(move |port, request| Box::pin(answer(port, request))),
            })),
            ended: RefCell::default(),
            declared: Declared {
                class: "Answering",
                spec: None,
                online: false,
            },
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
        let (class, number) = (self.container.declared.class, self.number);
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

    /// Waits up to a minute until something answers HTTP here. A container
    /// that cannot start, or stops before that, is an error that says why.
    pub async fn ready(&self) -> spelter::Result<()> {
        use spelter::futures::future::{Either, select};
        const PATIENCE: Duration = Duration::from_secs(60);
        let answered = std::pin::pin!(self.answered());
        let late = std::pin::pin!(::worker::Delay::from(PATIENCE));
        match select(answered, late).await {
            Either::Left((answered, _)) => answered,
            Either::Right(_) => Err(Error::not_ready(format!(
                "nothing answered on port {} of the container of the class {} for a minute",
                self.number, self.container.declared.class
            ))),
        }
    }

    async fn answered(&self) -> spelter::Result<()> {
        const PAUSE: Duration = Duration::from_millis(300);
        let (class, number) = (self.container.declared.class, self.number);
        loop {
            let mut request = Request::get("/");
            *request.method_mut() = http::Method::HEAD;
            let Err(error) = self.fetch(request).await else {
                return Ok(());
            };
            let ended = self.container.ended.borrow().clone();
            match ended.as_ref().map(|ended| ended.get()) {
                Some(Some(said)) => {
                    return Err(Error::msg(format!(
                        "the container of the class {class} ended before it answered on port {number}: {said}"
                    )));
                }
                None if !self.container.running() => return Err(error),
                _ => {}
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            if let Runs::Answering(_) = &self.container.runs {
                return Err(error);
            }
            ::worker::Delay::from(PAUSE).await;
        }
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

    #[test]
    fn the_internet_is_open_only_where_the_deploy_said_so() {
        struct Open;
        impl Object for Open {
            const CLASS: &'static str = "Open";
            const CONTAINER: Option<Spec> = Some(Spec::new(Image::rust("open")).open_internet());
            type Given = ();
            async fn start(_: crate::durable::State, _: &()) -> spelter::Result<Self> {
                Ok(Open)
            }
            async fn fetch(&self, _: &(), _: Request) -> spelter::Result<Response> {
                Ok(Response::ok(""))
            }
        }
        for (online, open) in [
            (None, false),
            (Some(r#"["Other"]"#), false),
            (Some("Open"), false),
            (Some(r#"["Other","Open"]"#), true),
        ] {
            let start = Start::new().env("A", "b");
            let options = Declared::of::<Open>(online).options(&start);
            let expected = serde_json::json!({"enableInternet": open, "env": {"A": "b"}});
            assert_eq!(
                serde_json::to_value(options).unwrap(),
                expected,
                "{online:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_late_word_of_an_end_is_not_of_the_container_started_after_it() {
        let container = Container::answering(|_, _| async { Err(Error::msg("not yet")) });
        let (first, second) = (container.started(), container.started());
        container.start(Start::new()).await.unwrap();
        let port = container.port(8080).unwrap();
        first.set("the first".to_owned()).unwrap();
        assert_eq!(port.ready().await.unwrap_err().to_string(), "not yet");
        second.set(end(Ok(()))).unwrap();
        assert_eq!(
            port.ready().await.unwrap_err().to_string(),
            "the container of the class Answering ended before it answered on port 8080: it exited with code 0, which Cloudflare also says when its image has no such command"
        );
    }

    #[test]
    fn a_binary_that_two_packages_have_is_built_from_the_one_named() {
        let package = |name: &str| {
            let targets = serde_json::json!([{"name": "server", "kind": ["bin"]}]);
            serde_json::json!({"name": name, "manifest_path": "/Cargo.toml", "targets": targets})
        };
        let workspace: spelter::CargoWorkspace = serde_json::from_value(serde_json::json!({
            "workspace_root": "/workspace", "target_directory": "/workspace/target",
            "packages": [package("echo"), package("chat")],
        }))
        .unwrap();
        let command = |image: Image| {
            let Source::Rust(name, package) = image.0 else {
                panic!("{image:?}");
            };
            let build = build::Build { name, package };
            build.binary(false).command(&workspace)
        };
        const SERVER: Image = Image::rust("server");
        let refused = command(SERVER).map(|_| ()).unwrap_err().to_string();
        assert!(refused.contains("multiple packages"), "{refused}");
        let command = command(SERVER.package("chat")).unwrap();
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(
            args.windows(2).any(|two| two == ["--package", "chat"]),
            "{args:?}"
        );
    }

    #[test]
    fn an_image_is_named_by_its_registry_path_and_digest() {
        let digest = format!("@sha256:{}", "0123456789abcdef".repeat(4));
        for (name, fine) in [
            ("docker.io/library/nginx", true),
            ("docker.io/library/nginx:1.29", true),
            ("registry.example.com:5000/team/app", true),
            ("localhost:5000/app", true),
            ("nginx", false),
            ("library/nginx", false),
            ("docker.io/", false),
            ("docker.io//nginx", false),
            ("docker.io/nginx/", false),
            ("docker.io/:1", false),
            (":5000/app", false),
            ("", false),
        ] {
            assert_eq!(pinned(format!("{name}{digest}").as_bytes()), fine, "{name}");
        }
        for loose in [
            "docker.io/library/nginx:1",
            "docker.io/library/nginx@sha256:0",
        ] {
            assert!(!pinned(loose.as_bytes()), "{loose}");
        }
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
