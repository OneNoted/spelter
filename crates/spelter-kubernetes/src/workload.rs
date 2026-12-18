//! What runs in a namespace: a [`Deployment`], a [`Job`] or a [`CronJob`].
//! Each is built from a handler, a plain `async fn` of what it is given, or
//! from a container image built elsewhere, such as a database.
//!
//! A workload is a resource like any other, declared as a type when
//! something else must name it. The program that declares it is the program
//! its pod runs: the provider gives the pod the workload's ID, and the pod
//! finds the handler the way the program declared it.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use axum::Router;
use serde_json::{Value, json};
use spelter::futures::future::LocalBoxFuture;
use spelter::{
    Bindings, Data, Declaration, Declare, Error, Given, Handle, Input, Output, Resource,
    ResourceExt, Result, Run, Scope, bail,
};

use crate::{
    Access, Kubernetes, Namespace, Object, ObjectAttrs, ObjectProps, Pod, RustImage,
    bindings::Serves,
    image::Container,
    manifest::ObjectKind,
    namespace::{Catalog, at_caller, dns},
    runtime,
};

/// The code of a workload that has none yet: neither a handler nor an
/// image. Give it one with `handler` or `image`. Until then it is not a
/// resource, so it can be neither declared nor added.
pub struct NoHandler(());

/// The code of a workload that runs a container image built elsewhere,
/// such as a database. It is the default, so `Deployment` alone is one.
pub struct Image(());

/// The port an HTTP handler is served on, unless the workload says another.
const HTTP_PORT: u16 = 8080;
/// The path the readiness probe asks, unless the workload says another.
const READY_PATH: &str = "/ready";

/// What every workload has, whatever its kind and code.
#[doc(hidden)]
pub struct Parts {
    declaration: Declaration,
    /// The image of a workload whose code was built elsewhere.
    image: Option<String>,
    /// How this program is built into the image its handler runs in.
    build: RustImage,
    env: BTreeMap<String, Variable>,
    command: Vec<String>,
    args: Vec<String>,
    cpu: Option<u32>,
    memory: Option<u32>,
    dependencies: Vec<Output<String>>,
    read_maps: BTreeSet<String>,
    user: Option<i64>,
    writable: bool,
    /// What its code is given, once a namespace has completed it.
    given: Option<Given>,
    /// Where it runs, once a namespace has completed it.
    placed: Option<Placed>,
}

/// What a workload's companions need from the namespace it was added to.
struct Placed {
    namespace: Namespace,
    labels: Value,
}

impl Parts {
    fn new(id: impl Into<String>) -> Self {
        Parts {
            declaration: Declaration::new(id),
            image: None,
            build: RustImage::new(),
            env: BTreeMap::new(),
            command: Vec::new(),
            args: Vec::new(),
            cpu: None,
            memory: None,
            dependencies: Vec::new(),
            read_maps: BTreeSet::new(),
            user: Some(65532),
            writable: false,
            given: None,
            placed: None,
        }
    }

    fn id(&self) -> &str {
        self.declaration.id()
    }

    /// What its code is given, or why it has nothing yet.
    fn given(&self) -> Result<Given> {
        self.given.clone().ok_or_else(|| {
            Error::invalid(
                "a workload runs in a namespace. Add it with `ns.add(...)` rather than `cx.add(...)`",
            )
        })
    }
}

/// A Deployment: long-running pods, rolled out one revision at a time. With
/// a port it has a ClusterIP Service of the same name, which other workloads
/// bind as [`Service<T>`](crate::Service).
///
/// ```no_run
/// use axum::{Router, routing::get};
/// use spelter::prelude::*;
/// use spelter_kubernetes::{Deployment, Namespace, config_key};
///
/// config_key!(Greeting, "page", "greeting");
///
/// #[derive(Bindings)]
/// pub struct Web {
///     greeting: Greeting,
/// }
///
/// async fn serve(web: Web) -> Result<Router> {
///     let greeting = web.greeting.value().to_owned();
///     Ok(Router::new().route("/", get(async move || greeting)))
/// }
///
/// declare! {
///     pub Site: Deployment<Web> = Deployment::new("web").handler(serve);
/// }
///
/// async fn stack(cx: Scope) -> Result<Outputs> {
///     let ns = Namespace::stage(&cx)?;
///     ns.config_map("page", [("greeting", "Hello")])?;
///     let web = ns.add(Site);
///     Ok(outputs! { service: web.name() })
/// }
/// ```
pub struct Deployment<B = Image> {
    parts: Parts,
    handler: Option<Handler<B>>,
    rollout: Rollout,
}

/// What a Deployment's code is.
enum Handler<B> {
    Serve(runtime::Serve<B>),
    Run(runtime::Process<B>),
}

/// What a Deployment's handler returns, which chooses how its pod runs it:
/// a [`Router`] that Spelter serves, or `()` for a process that runs until
/// it ends or is told to stop.
#[diagnostic::on_unimplemented(
    message = "a Deployment's handler returns `Result<Router>` to be served or `Result<()>` to run until it ends, not `Result<{Self}>`",
    label = "this handler's result chooses neither"
)]
pub trait Returns: Sized + 'static {
    #[doc(hidden)]
    fn code<B: Bindings<Pod>>(handler: Code<Self, B>) -> Kinds<B>;
}

#[doc(hidden)]
pub type Code<T, B> = Box<dyn FnOnce(B) -> LocalBoxFuture<'static, Result<T>> + Send>;

/// How a pod runs a Deployment's handler.
#[doc(hidden)]
pub struct Kinds<B>(Handler<B>);

impl Returns for Router {
    fn code<B: Bindings<Pod>>(handler: Code<Self, B>) -> Kinds<B> {
        Kinds(Handler::Serve(handler))
    }
}

impl Returns for () {
    fn code<B: Bindings<Pod>>(handler: Code<Self, B>) -> Kinds<B> {
        Kinds(Handler::Run(handler))
    }
}

struct Rollout {
    replicas: Option<u32>,
    autoscaled: bool,
    port: Option<u16>,
    ready: Option<String>,
    progress_deadline_seconds: u32,
    recreate: bool,
}

/// A Job: one run to completion, such as a database migration. Its name
/// changes with its pod template, so a changed Job runs again. What depends
/// on it waits until it has completed.
pub struct Job<B = Image> {
    parts: Parts,
    handler: Option<runtime::Process<B>>,
    first: bool,
}

/// A CronJob: a Job on a schedule. Overlapping runs are forbidden.
pub struct CronJob<B = Image> {
    parts: Parts,
    handler: Option<runtime::Process<B>>,
    schedule: String,
}

fn boxed<B, T, F, Fut>(handler: F) -> Code<T, B>
where
    B: Bindings<Pod>,
    F: FnOnce(B) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T>> + 'static,
{
    Box::new(move |given| Box::pin(handler(given)))
}

impl Deployment<NoHandler> {
    /// A Deployment with this ID, which is also its Kubernetes name. Give
    /// it code with [`handler`](Self::handler) or an image with
    /// [`image`](Self::image).
    pub fn new(id: impl Into<String>) -> Self {
        Deployment {
            parts: Parts::new(id),
            handler: None,
            rollout: Rollout {
                replicas: None,
                autoscaled: false,
                port: None,
                ready: None,
                progress_deadline_seconds: 120,
                recreate: false,
            },
        }
    }

    /// Run `handler`, a plain `async fn` of what the workload is given.
    /// What it returns chooses how:
    ///
    /// - A [`Router`] is served. Spelter listens on port 8080 unless
    ///   [`port`](Self::port) says otherwise, answers the readiness probe
    ///   at `/ready` unless the routes answer it, and finishes the requests
    ///   in flight when the pod is asked to stop. Other workloads can call
    ///   it as [`Service<T>`](crate::Service).
    /// - `()` is a process that is not HTTP, such as a queue consumer, which
    ///   runs until it ends or is told to stop. Without a port it is ready
    ///   once what it is given has connected and its own code has started.
    ///   Select on [`shutdown`](crate::shutdown) to stop cleanly.
    pub fn handler<B, T, F, Fut>(self, handler: F) -> Deployment<B>
    where
        B: Bindings<Pod>,
        T: Returns,
        F: FnOnce(B) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + 'static,
    {
        Deployment {
            parts: self.parts,
            handler: Some(T::code(boxed(handler)).0),
            rollout: self.rollout,
        }
    }

    /// Run a container image built elsewhere. Use an image pinned by
    /// `repository@sha256:…` for a saved approval.
    pub fn image(self, reference: impl Into<String>) -> Deployment<Image> {
        let mut parts = self.parts;
        parts.image = Some(reference.into());
        Deployment {
            parts,
            handler: None,
            rollout: self.rollout,
        }
    }
}

impl Job<NoHandler> {
    /// A Job with this ID. Give it code with [`handler`](Self::handler) or
    /// an image with [`image`](Self::image).
    pub fn new(id: impl Into<String>) -> Self {
        Job {
            parts: Parts::new(id),
            handler: None,
            first: false,
        }
    }

    /// Run `handler`, a plain `async fn` of what the Job is given, to
    /// completion.
    pub fn handler<B, F, Fut>(self, handler: F) -> Job<B>
    where
        B: Bindings<Pod>,
        F: FnOnce(B) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + 'static,
    {
        Job {
            parts: self.parts,
            handler: Some(boxed(handler)),
            first: self.first,
        }
    }

    /// Run a container image built elsewhere.
    pub fn image(self, reference: impl Into<String>) -> Job<Image> {
        let mut parts = self.parts;
        parts.image = Some(reference.into());
        Job {
            parts,
            handler: None,
            first: self.first,
        }
    }
}

impl CronJob<NoHandler> {
    /// A CronJob with this ID that runs on `schedule`, in cron syntax. Give
    /// it code with [`handler`](Self::handler) or an image with
    /// [`image`](Self::image).
    pub fn new(id: impl Into<String>, schedule: impl Into<String>) -> Self {
        CronJob {
            parts: Parts::new(id),
            handler: None,
            schedule: schedule.into(),
        }
    }

    /// Run `handler`, a plain `async fn` of what the CronJob is given, on
    /// each run, to completion.
    pub fn handler<B, F, Fut>(self, handler: F) -> CronJob<B>
    where
        B: Bindings<Pod>,
        F: FnOnce(B) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + 'static,
    {
        CronJob {
            parts: self.parts,
            handler: Some(boxed(handler)),
            schedule: self.schedule,
        }
    }

    /// Run a container image built elsewhere.
    pub fn image(self, reference: impl Into<String>) -> CronJob<Image> {
        let mut parts = self.parts;
        parts.image = Some(reference.into());
        CronJob {
            parts,
            handler: None,
            schedule: self.schedule,
        }
    }
}

impl<B> Deployment<B> {
    /// Expose a ClusterIP Service on this port. A handler that serves HTTP
    /// has one on 8080 already.
    pub fn port(mut self, port: u16) -> Self {
        self.rollout.port = Some(port);
        self
    }
    /// The path the readiness probe asks with GET, on the Service's port.
    /// Without one an image's port is checked with TCP, and an HTTP handler
    /// is asked at `/ready`.
    pub fn readiness(mut self, path: impl Into<String>) -> Self {
        self.rollout.ready = Some(path.into());
        self
    }
    /// Own the replica count. Without this, Spelter never declares
    /// `spec.replicas`: Kubernetes starts one pod and `kubectl scale` or
    /// another controller may change the count without causing drift.
    pub fn replicas(mut self, count: u32) -> Self {
        self.rollout.replicas = Some(count);
        self
    }
    /// Leave the replica count to a HorizontalPodAutoscaler or another
    /// controller. This drops a count set earlier, for example by the
    /// declaration a stage starts from. A later
    /// [`replicas`](Self::replicas) call is an error.
    pub fn autoscaled(mut self) -> Self {
        self.rollout.replicas = None;
        self.rollout.autoscaled = true;
        self
    }
    /// How long a rollout may stall before Kubernetes marks it failed.
    /// Must exceed three seconds. By default a rollout has two minutes.
    pub fn progress_deadline_seconds(mut self, seconds: u32) -> Self {
        self.rollout.progress_deadline_seconds = seconds;
        self
    }
    /// Shut down old pods before starting new ones, for a single writer.
    pub fn recreate(mut self) -> Self {
        self.rollout.recreate = true;
        self
    }
}

impl<B> Job<B> {
    /// Every other workload in the namespace that runs this program waits
    /// until this Job has completed, as services wait for their migration.
    pub fn runs_first(mut self) -> Self {
        self.first = true;
        self
    }
}

/// Methods every workload has.
macro_rules! common {
    ($($kind:ident),+) => {$(
        impl<B> $kind<B> {
            /// Public configuration. For credentials use a binding, or for an
            /// image, [`secret`](Self::secret).
            pub fn env(mut self, key: &str, value: impl Into<String>) -> Self {
                self.parts.env.insert(key.into(), Variable::Plain(value.into()));
                self
            }
            /// Allow a single GET on a named ConfigMap through the Kubernetes
            /// API. A pod that only reads configuration keys needs no API token.
            pub fn read_config_map(mut self, name: &str) -> Self {
                self.parts.read_maps.insert(name.into());
                self
            }
            /// Start only once `dependency` is ready, or for a Job, completed.
            pub fn after(mut self, dependency: &Handle<Object>) -> Self {
                self.parts.dependencies.push(dependency.name.clone());
                self
            }
            /// CPU request in millicores.
            pub fn cpu_millis(mut self, millis: u32) -> Self {
                self.parts.cpu = Some(millis);
                self
            }
            /// Memory request and limit in MiB.
            pub fn memory_mib(mut self, mib: u32) -> Self {
                self.parts.memory = Some(mib);
                self
            }
        }

        impl<B: Bindings<Pod>> $kind<B> {
            /// How this program is built into the image its handler runs in,
            /// when the default does not fit.
            pub fn build(mut self, image: RustImage) -> Self {
                self.parts.build = image;
                self
            }
        }

        impl $kind<Image> {
            /// Replace the image's entrypoint.
            pub fn command(mut self, command: impl IntoIterator<Item = impl Into<String>>) -> Self {
                self.parts.command = command.into_iter().map(Into::into).collect();
                self
            }
            /// Arguments for the image's command.
            pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
                self.parts.args = args.into_iter().map(Into::into).collect();
                self
            }
            /// Use the UID configured by an existing non-root image.
            pub fn run_as(mut self, uid: u32) -> Self {
                self.parts.user = Some(uid.into());
                self
            }
            /// For images that write to their container filesystem.
            pub fn writable_root(mut self) -> Self {
                self.parts.writable = true;
                self
            }
            /// Give the image a typed key in a variable, as in
            /// `.secret::<DatabasePassword>("POSTGRES_PASSWORD")`.
            pub fn secret<S: crate::SecretKey>(mut self, variable: &str) -> Self {
                self.parts.env.insert(
                    variable.into(),
                    Variable::Secret {
                        name: S::NAME.into(),
                        key: S::KEY.into(),
                        generated: S::GENERATED,
                    },
                );
                self
            }
            /// Give the image a key of an existing Secret in a variable. No
            /// Secret is created or adopted.
            pub fn secret_key(mut self, variable: &str, name: &str, key: &str) -> Self {
                self.parts.env.insert(
                    variable.into(),
                    Variable::Secret {
                        name: name.into(),
                        key: key.into(),
                        generated: false,
                    },
                );
                self
            }
            /// Give the image a ConfigMap key in a variable.
            pub fn config_key(mut self, variable: &str, name: &str, key: &str) -> Self {
                self.parts.env.insert(
                    variable.into(),
                    Variable::Config {
                        name: name.into(),
                        key: key.into(),
                    },
                );
                self
            }
        }
    )+};
}

common!(Deployment, Job, CronJob);

/// What a namespace needs of a workload. Sealed: only the three kinds have it.
#[doc(hidden)]
pub trait Kind: ObjectKind + Send {
    fn parts(&self) -> &Parts;
    fn parts_mut(&mut self) -> &mut Parts;
    /// What its code is given, as the deployer grants it.
    fn grants(cx: &Scope) -> Result<Given>;
    /// Whether its code is this program, built into its image.
    fn rust(&self) -> bool;
    /// The port of its Service.
    fn port(&self) -> Option<u16> {
        None
    }
    /// A long-running process with no network check: it marks itself ready.
    fn reports_ready(&self) -> bool {
        false
    }
    /// What the program's other workloads in its namespace wait for.
    fn runs_first(&self) -> bool {
        false
    }
    /// The object around the pod template.
    fn render(&self, name: &str, template: Value, dev: bool) -> Result<Value>;
    /// The name and port a caller reaches it at.
    fn endpoint(&self) -> Result<(String, u16)> {
        bail!("{} has no Service", self.parts().id())
    }
}

/// A Deployment, Job or CronJob with code or an image: what
/// [`Namespace::add`] runs.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has neither a handler nor an image",
    label = "nothing to run",
    note = "give it code with `.handler(f)`, a plain `async fn` of what it is given, or a container image with `.image(reference)`"
)]
pub trait Workload: Kind {}

/// What [`Namespace::add`] takes: a Deployment, Job or CronJob that has
/// code or an image, as a value or as the type that declares it.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a workload with something to run",
    label = "not a Deployment, Job or CronJob with a handler or an image",
    note = "give a Deployment, Job or CronJob its code with `.handler(f)`, a plain `async fn` of what it is given, or a container image with `.image(reference)`"
)]
pub trait Runs {
    #[doc(hidden)]
    type Workload: Workload;
    #[doc(hidden)]
    fn workload(self, stack: &spelter::StackInfo) -> Self::Workload;
}

// Report what ns.add was given, not the bound inside: a Deployment
// without code would otherwise be reported as bindings a pod cannot be
// given.
#[diagnostic::do_not_recommend]
impl<D: Declare> Runs for D
where
    D::Resource: Workload,
{
    type Workload = D::Resource;
    fn workload(self, stack: &spelter::StackInfo) -> D::Resource {
        self.declare(stack)
    }
}

impl<B: Bindings<Pod>> Kind for Deployment<B> {
    fn parts(&self) -> &Parts {
        &self.parts
    }
    fn parts_mut(&mut self) -> &mut Parts {
        &mut self.parts
    }
    fn grants(cx: &Scope) -> Result<Given> {
        Given::of::<Pod, B>(cx)
    }
    fn rust(&self) -> bool {
        true
    }
    fn port(&self) -> Option<u16> {
        let serving = matches!(self.handler, Some(Handler::Serve(_)));
        self.rollout.port.or(serving.then_some(HTTP_PORT))
    }
    fn reports_ready(&self) -> bool {
        Kind::port(self).is_none()
    }
    fn render(&self, name: &str, template: Value, dev: bool) -> Result<Value> {
        let serving = matches!(self.handler, Some(Handler::Serve(_)));
        let ready = self.rollout.ready.clone();
        rollout(
            &self.rollout,
            Kind::port(self),
            ready.or(serving.then(|| READY_PATH.into())),
            name,
            template,
            dev,
        )
    }
    fn endpoint(&self) -> Result<(String, u16)> {
        endpoint(self)
    }
}

impl Kind for Deployment<Image> {
    fn parts(&self) -> &Parts {
        &self.parts
    }
    fn parts_mut(&mut self) -> &mut Parts {
        &mut self.parts
    }
    fn grants(_: &Scope) -> Result<Given> {
        Ok(Given::default())
    }
    fn rust(&self) -> bool {
        false
    }
    fn port(&self) -> Option<u16> {
        self.rollout.port
    }
    fn render(&self, name: &str, template: Value, dev: bool) -> Result<Value> {
        rollout(
            &self.rollout,
            self.rollout.port,
            self.rollout.ready.clone(),
            name,
            template,
            dev,
        )
    }
    fn endpoint(&self) -> Result<(String, u16)> {
        endpoint(self)
    }
}

/// A Deployment's name and port, which callers use. One without a port
/// has no Service.
fn endpoint(deployment: &impl Kind) -> Result<(String, u16)> {
    let id = deployment.parts().id();
    match deployment.port() {
        Some(port) => Ok((dns(id), port)),
        None => bail!("{id} has no Service: give the Deployment a port"),
    }
}

impl<B: Bindings<Pod>> Serves for Deployment<B> {}
impl Serves for Deployment<Image> {}

macro_rules! jobs {
    ($($kind:ident),+) => {$(
        impl<B: Bindings<Pod>> Kind for $kind<B> {
            fn parts(&self) -> &Parts {
                &self.parts
            }
            fn parts_mut(&mut self) -> &mut Parts {
                &mut self.parts
            }
            fn grants(cx: &Scope) -> Result<Given> {
                Given::of::<Pod, B>(cx)
            }
            fn rust(&self) -> bool {
                true
            }
            fn runs_first(&self) -> bool {
                $kind::runs_first_(self)
            }
            fn render(&self, name: &str, template: Value, _dev: bool) -> Result<Value> {
                $kind::render_(self, name, template)
            }
        }

        impl Kind for $kind<Image> {
            fn parts(&self) -> &Parts {
                &self.parts
            }
            fn parts_mut(&mut self) -> &mut Parts {
                &mut self.parts
            }
            fn grants(_: &Scope) -> Result<Given> {
                Ok(Given::default())
            }
            fn rust(&self) -> bool {
                false
            }
            fn runs_first(&self) -> bool {
                $kind::runs_first_(self)
            }
            fn render(&self, name: &str, template: Value, _dev: bool) -> Result<Value> {
                $kind::render_(self, name, template)
            }
        }
    )+};
}

jobs!(Job, CronJob);

impl<B> Job<B> {
    fn runs_first_(&self) -> bool {
        self.first
    }
    fn render_(&self, name: &str, template: Value) -> Result<Value> {
        let spec = job(template);
        let name = job_name(name, &spec["template"])?;
        Ok(json!({"apiVersion":"batch/v1","kind":"Job","metadata":{"name":name},"spec":spec}))
    }
}

impl<B> CronJob<B> {
    fn runs_first_(&self) -> bool {
        false
    }
    fn render_(&self, name: &str, template: Value) -> Result<Value> {
        if name.len() > 52 {
            bail!("CronJob name must fit in 52 characters");
        }
        Ok(json!({
            "apiVersion":"batch/v1","kind":"CronJob","metadata":{"name":name},
            "spec":{"schedule":self.schedule,"concurrencyPolicy":"Forbid","jobTemplate":{"spec":job(template)}}
        }))
    }
}

/// A workload is one Kubernetes object, managed like any other. Its
/// ServiceAccount, its Role and RoleBinding when it reads ConfigMaps
/// through the API, and its Service when it has a port, go with it.
macro_rules! resources {
    ($($kind:ident),+) => {$(
        impl<B: Bindings<Pod>> Resource for $kind<B> {
            const TYPE: &'static str = Object::TYPE;
            const ORIGIN: &'static str = Object::ORIGIN;
            type Props = ObjectProps;
            type Secrets = ();
            type Attrs = ObjectAttrs;
            type Provider = Kubernetes;

            fn declaration(&self) -> &Declaration {
                &self.parts.declaration
            }
            fn declaration_mut(&mut self) -> &mut Declaration {
                &mut self.parts.declaration
            }
            fn secrets(_: Data) -> Result<()> {
                Ok(())
            }
            fn given(&self, _: &Scope) -> Result<Given> {
                self.parts.given()
            }
            fn companions(&self, cx: &Scope, this: &Handle<Self>) {
                companions(self, cx, this);
            }
            fn run(self) -> Option<Run> {
                self.code()
            }
        }

        impl Resource for $kind<Image> {
            const TYPE: &'static str = Object::TYPE;
            const ORIGIN: &'static str = Object::ORIGIN;
            type Props = ObjectProps;
            type Secrets = ();
            type Attrs = ObjectAttrs;
            type Provider = Kubernetes;

            fn declaration(&self) -> &Declaration {
                &self.parts.declaration
            }
            fn declaration_mut(&mut self) -> &mut Declaration {
                &mut self.parts.declaration
            }
            fn secrets(_: Data) -> Result<()> {
                Ok(())
            }
            fn given(&self, _: &Scope) -> Result<Given> {
                self.parts.given()
            }
            fn companions(&self, cx: &Scope, this: &Handle<Self>) {
                companions(self, cx, this);
            }
        }

        impl<B: Bindings<Pod>> ObjectKind for $kind<B> {}
        impl ObjectKind for $kind<Image> {}
        impl<B: Bindings<Pod>> Workload for $kind<B> {}
        impl Workload for $kind<Image> {}
    )+};
}

resources!(Deployment, Job, CronJob);

impl<B: Bindings<Pod>> Deployment<B> {
    /// What the pod runs: the routes on the Service's port, or the process.
    fn code(self) -> Option<Run> {
        let port = Kind::port(&self).unwrap_or(HTTP_PORT);
        let ready = self.rollout.ready.unwrap_or_else(|| READY_PATH.into());
        let name = self.parts.id().to_owned();
        Some(match self.handler? {
            Handler::Serve(serve) => runtime::serve::<B>(name, serve, port, ready),
            Handler::Run(process) => runtime::process::<B>(name, process),
        })
    }
}

impl<B: Bindings<Pod>> Job<B> {
    fn code(self) -> Option<Run> {
        let name = self.parts.id().to_owned();
        Some(runtime::process::<B>(name, self.handler?))
    }
}

impl<B: Bindings<Pod>> CronJob<B> {
    fn code(self) -> Option<Run> {
        let name = self.parts.id().to_owned();
        Some(runtime::process::<B>(name, self.handler?))
    }
}

/// The objects one workload became.
pub struct Deployed {
    pub workload: Handle<Object>,
    pub service: Option<Handle<Object>>,
    name: String,
    namespace: String,
    port: Option<u16>,
}

impl Deployed {
    /// Its Kubernetes name, which is also its Service's.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The port of its Service, if it has one.
    pub fn port(&self) -> Option<u16> {
        self.port
    }
}

impl std::ops::Deref for Deployed {
    type Target = Handle<Object>;
    fn deref(&self) -> &Self::Target {
        &self.workload
    }
}

impl Namespace {
    /// Run a workload in this namespace: a Deployment, Job or CronJob,
    /// given as the type that declares it or as a value.
    ///
    /// The ConfigMaps, Secrets and Services it binds may be declared before
    /// or after it. It is completed once the program has finished
    /// ([`Scope::on_settle`]). Its ID is its Kubernetes name, and its
    /// ServiceAccount, Role, RoleBinding and Service have IDs below it, such
    /// as `redirect/Service`.
    ///
    /// A mistake in it is reported with the program's other mistakes once
    /// the program has finished, with the `ns.add` it was made in, as
    /// `cx.add` collects its own.
    #[track_caller]
    pub fn add<D: Runs>(&self, workload: D) -> Deployed {
        let added = format!(
            "ns.add({}) at {}",
            plain(std::any::type_name::<D>()),
            std::panic::Location::caller()
        );
        let workload = workload.workload(self.cx.info());
        let id = workload.parts().id().to_owned();
        let port = workload.port();
        match self.place(workload, &added) {
            Ok(deployed) => deployed,
            Err(error) => {
                let error = error.context(added);
                self.cx.on_settle(move || Err(error));
                // Callers are told what is wrong here, not that the
                // workload they bind is missing.
                let service = port.and_then(|port| self.service(&id, &dns(&id), port).ok());
                Deployed {
                    workload: self.cx.reference::<Object>(&id),
                    service,
                    name: dns(&id),
                    namespace: self.name.clone(),
                    port,
                }
            }
        }
    }

    /// Check a workload and declare it once the program has finished.
    #[track_caller]
    fn place<W: Workload>(&self, workload: W, added: &str) -> Result<Deployed> {
        let id = workload.parts().id().to_owned();
        let name = crate::namespace::named("workload", &id)?;
        // Before a workload was built from a handler, its object had the ID
        // `{id}/Workload`. A stack deployed then moves to this ID by itself,
        // and its companions, whose IDs did not change, stay where they are.
        let mut workload = workload.renamed_from(format!("{id}/Workload"));
        // What is completed at the settle step keeps this source location.
        let scope = at_caller(&self.cx);
        self.note(&workload);
        let (rust, port, ready) = (workload.rust(), workload.port(), workload.reports_ready());
        let first = workload.runs_first();
        let given = W::grants(&self.cx);
        // The declared types that bindings named as Service<T>, for a
        // Service that is missing at the end.
        let named = crate::bindings::named_services();
        let given = given?;
        self.catalog.lock().unwrap().named.extend(named);
        let parts = workload.parts_mut();
        if parts.user.is_none_or(|uid| uid <= 0) {
            bail!("workloads must use a non-root UID");
        }
        if !rust
            && parts
                .image
                .as_deref()
                .is_none_or(|image| image.trim().is_empty())
        {
            bail!("missing container image for {name}");
        }
        let accesses = parts.request(&given, self)?;
        if port == Some(0) {
            bail!("service port must not be zero");
        }
        let handle = self.cx.reference::<Object>(&id);
        if rust {
            // The pod runs this program, which finds its handler by this ID.
            for (variable, value) in [
                (spelter::FUNCTION_ENV, handle.id()),
                (spelter::STAGE_ENV, self.cx.stage()),
            ] {
                parts
                    .env
                    .insert(variable.into(), Variable::Plain(value.to_owned()));
            }
            if ready {
                let file = format!("{RUNTIME_DIRECTORY}/ready");
                parts
                    .env
                    .insert(runtime::READY_FILE.into(), Variable::Plain(file));
            }
        }
        let service = match port {
            Some(port) => Some(self.service(&id, &name, port)?),
            None => None,
        };
        if first {
            self.catalog.lock().unwrap().first.push(handle.clone());
        }
        let ns = self.clone();
        let added = added.to_owned();
        self.cx.on_settle(move || {
            // The pod needs only the handler. Its object is the deployer's.
            if !scope.is_runtime() {
                let catalog = ns.catalog.lock().unwrap();
                complete(&mut workload, &ns, given, accesses, &catalog)
                    .map_err(|error| error.context(added))?;
            }
            scope.add(workload);
            Ok(())
        });
        Ok(Deployed {
            workload: handle,
            service,
            name,
            namespace: self.name.clone(),
            port,
        })
    }

    /// Register the Service of the workload `id`, which goes with it.
    fn service(&self, id: &str, name: &str, port: u16) -> Result<Handle<Object>> {
        let service = self.cx.scope(id).reference::<Object>("Service");
        let mut catalog = self.catalog.lock().unwrap();
        if catalog
            .services
            .get(name)
            .is_some_and(|s| s.handle.is_none())
        {
            bail!("Service {name} was already declared as borrowed");
        }
        catalog.services.insert(
            name.to_owned(),
            crate::namespace::Service {
                port,
                handle: Some(service.clone()),
            },
        );
        Ok(service)
    }

    /// A named HTTP route. The cluster must have the selected ingress controller.
    #[track_caller]
    pub fn ingress(
        &self,
        id: &str,
        class: &str,
        host: &str,
        target: &Deployed,
    ) -> Result<Handle<Object>> {
        let (Some(port), Some(service)) = (target.port, &target.service) else {
            bail!("Ingress {id} needs a Service");
        };
        let name = crate::namespace::named("Ingress", id)?;
        if target.namespace != self.name || class.is_empty() || host.is_empty() {
            bail!("Ingress {id} needs a class, a host and a Service in the same namespace");
        }
        self.object(
            &self.cx,
            id,
            json!({
                "apiVersion":"networking.k8s.io/v1","kind":"Ingress","metadata":{"name":name},
                "spec":{"ingressClassName":class,"rules":[{"host":host,"http":{"paths":[{
                    "path":"/","pathType":"Prefix",
                    "backend":{"service":{"name":target.name,"port":{"number":port}}}
                }]}}]}
            }),
            vec![service.name.clone()],
        )
    }
}

/// Resolve what a workload binds against everything its namespace
/// declared, and give it its manifest.
fn complete<K: Kind>(
    workload: &mut K,
    ns: &Namespace,
    mut given: Given,
    accesses: Vec<(String, Access)>,
    catalog: &Catalog,
) -> Result<()> {
    let id = workload.parts().id().to_owned();
    let name = dns(&id);
    let rust = workload.rust();
    let first = workload.runs_first();
    let below = ns.cx.scope(&id);
    let parts = workload.parts_mut();
    let config_digest = parts.link(&mut given, accesses, catalog)?;
    if rust && !first {
        for job in &catalog.first {
            parts.dependencies.push(job.name.clone());
        }
    }
    let container = match &parts.image {
        Some(reference) => Container::from(reference.clone()),
        None => parts.build.clone().declare(&ns.cx)?,
    };
    if let Some(delivered) = container.delivered() {
        parts.dependencies.push(delivered);
    }
    parts
        .dependencies
        .push(below.reference::<Object>("Account").name.clone());
    if !parts.read_maps.is_empty() {
        let binding = below.reference::<Object>("RoleBinding");
        parts.dependencies.push(binding.name.clone());
    }
    if let Some(parent) = &ns.parent {
        parts.dependencies.push(parent.name.clone());
    }
    let env = parts
        .env
        .clone()
        .into_iter()
        .map(|(key, value)| match value {
            // A rotated generated Secret has a new name. Pods that read
            // it change with it, so Deployments roll and Jobs run again.
            Variable::Secret {
                name,
                key: secret_key,
                generated,
            } => Variable::Secret {
                name: catalog.secret_name(&name),
                key: secret_key,
                generated,
            }
            .render(key),
            value => value.render(key),
        })
        .collect::<Vec<_>>();
    let mut container_spec = json!({
        "name":name,"image":container.reference(),"imagePullPolicy":"IfNotPresent",
        "securityContext":{"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":!parts.writable,
            "capabilities":{"drop":["ALL"]}}
    });
    if !env.is_empty() {
        container_spec["env"] = json!(env);
    }
    if !parts.command.is_empty() {
        container_spec["command"] = json!(parts.command);
    }
    if !parts.args.is_empty() {
        container_spec["args"] = json!(parts.args);
    }
    if let Some(cpu) = parts.cpu {
        container_spec["resources"]["requests"]["cpu"] = json!(format!("{cpu}m"));
    }
    if let Some(mem) = parts.memory {
        let amount = json!(format!("{mem}Mi"));
        container_spec["resources"]["requests"]["memory"] = amount.clone();
        container_spec["resources"]["limits"]["memory"] = amount;
    }
    let labels = labels(&ns.cx, &name);
    let mut template = json!({
        "metadata":{"labels":labels},
        "spec":{"serviceAccountName":name,"automountServiceAccountToken":!parts.read_maps.is_empty(),
            "enableServiceLinks":false,"securityContext":{"runAsNonRoot":true,
                "runAsUser":parts.user,"seccompProfile":{"type":"RuntimeDefault"}},
            "containers":[container_spec]}
    });
    if let Some(digest) = config_digest {
        template["metadata"]["annotations"]["spelter.run/config"] = json!(digest);
    }
    // Programs and libraries write temporary files. The root stays
    // read-only, and the scratch space goes with the pod.
    mount(&mut template, "tmp", "/tmp", json!({}));
    let dev = matches!(ns.cx.phase(), spelter::Phase::Dev);
    let reports_ready = rust && workload.reports_ready();
    if reports_ready {
        runtime_readiness(&mut template, dev);
    }
    let manifest = workload.render(&name, template, dev)?;
    let manifest = ns.manifest(&id, manifest)?;
    let manifest = container.pin(name, manifest)?;
    let parts = workload.parts_mut();
    let dependencies = Input::<Vec<String>>::list(std::mem::take(&mut parts.dependencies));
    parts.declaration.set("manifest", manifest);
    parts.declaration.set("after", dependencies);
    parts.given = Some(given);
    parts.placed = Some(Placed {
        namespace: ns.clone(),
        labels,
    });
    Ok(())
}

/// Declare the objects that go with a workload, below its ID.
fn companions<K: Kind>(workload: &K, cx: &Scope, this: &Handle<K>) {
    let parts = workload.parts();
    let Some(Placed { namespace, labels }) = &parts.placed else {
        // A running pod declares no objects.
        return;
    };
    let name = dns(parts.id());
    let below = cx.scope(parts.id());
    let declare = |id: &str, object: Value, after: Vec<Output<String>>| {
        // A mistake here is one in the namespace's own objects, which the
        // workload's completion already checked.
        if let Err(error) = namespace.object(&below, id, object, after) {
            cx.on_settle(move || Err(error));
        }
    };
    declare(
        "Account",
        json!({
            "apiVersion":"v1","kind":"ServiceAccount","metadata":{"name":name},
            "automountServiceAccountToken":false
        }),
        vec![],
    );
    if !parts.read_maps.is_empty() {
        declare(
            "Role",
            json!({
                "apiVersion":"rbac.authorization.k8s.io/v1","kind":"Role","metadata":{"name":name},
                "rules":[{"apiGroups":[""],"resources":["configmaps"],"resourceNames":parts.read_maps,"verbs":["get"]}]
            }),
            vec![],
        );
        let (account, role) = (
            below.reference::<Object>("Account"),
            below.reference::<Object>("Role"),
        );
        declare(
            "RoleBinding",
            json!({
                "apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding","metadata":{"name":name},
                "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"Role","name":name},
                "subjects":[{"kind":"ServiceAccount","name":name,"namespace":namespace.name}]
            }),
            vec![account.name.clone(), role.name.clone()],
        );
    }
    if let Some(port) = workload.port() {
        declare(
            "Service",
            json!({
                "apiVersion":"v1","kind":"Service","metadata":{"name":name},
                "spec":{"selector":labels,"ports":[{"name":"app","port":port,"targetPort":"app"}]}
            }),
            vec![this.name.clone()],
        );
    }
}

impl Parts {
    /// Wire the binding requests that need no other declaration: injected
    /// variables, ConfigMap reads, the wiring table and generated keys.
    /// Return each binding's access, to resolve once the namespace is complete.
    #[track_caller]
    fn request(&mut self, bindings: &Given, ns: &Namespace) -> Result<Vec<(String, Access)>> {
        if self.env.keys().any(|key| key.starts_with("SPELTER_")) {
            bail!("SPELTER_ environment variables are reserved for pod bindings");
        }
        let grants = bindings.static_grants::<Pod>()?;
        // A typed Rust binding and a third-party image can request the
        // same key. Resolve it once in the namespace, before wiring either.
        let generated = grants
            .values()
            .flat_map(|grant| &grant.allow)
            .filter_map(|access| match access {
                Access::SecretKey {
                    name,
                    key,
                    generated: true,
                    ..
                } => Some((name, key)),
                _ => None,
            });
        let environment = self.env.values().filter_map(|variable| match variable {
            Variable::Secret {
                name,
                key,
                generated: true,
            } => Some((name, key)),
            _ => None,
        });
        for (name, key) in generated.chain(environment).collect::<BTreeSet<_>>() {
            ns.random_secret(name, &[key])?;
        }
        let mut fields = BTreeMap::new();
        let mut accesses = Vec::new();
        for (field, grant) in grants {
            for access in grant.allow {
                match &access {
                    Access::Service { .. } => {}
                    Access::SecretKey {
                        name,
                        key,
                        variable,
                        generated,
                    } => self.inject(
                        &field,
                        "SPELTER_KEY_",
                        variable.clone(),
                        Variable::Secret {
                            name: name.clone(),
                            key: key.clone(),
                            generated: *generated,
                        },
                    )?,
                    Access::ConfigKey {
                        name,
                        key,
                        variable,
                    } => self.inject(
                        &field,
                        "SPELTER_CONFIG_",
                        variable.clone(),
                        Variable::Config {
                            name: name.clone(),
                            key: key.clone(),
                        },
                    )?,
                    Access::ConfigMap { name } => {
                        self.read_maps.insert(name.clone());
                    }
                }
                accesses.push((field.clone(), access));
            }
            fields.insert(field, grant.wiring);
        }
        if !fields.is_empty() {
            self.env.insert(
                "SPELTER_BINDINGS".into(),
                Variable::Plain(serde_json::to_string(&fields)?),
            );
        }
        for item in self.env.values() {
            if let Variable::Secret { name, key, .. } | Variable::Config { name, key } = item
                && !crate::manifest::valid_data_key(key)
            {
                let kind = if matches!(item, Variable::Secret { .. }) {
                    "Secret"
                } else {
                    "ConfigMap"
                };
                bail!("{kind} {name} has an invalid key {key:?}");
            }
        }
        Ok(accesses)
    }

    /// Resolve names against everything the program declared in the
    /// namespace: targets and dependencies for the graph, and a digest of
    /// managed ConfigMaps so that a change rolls the workload.
    fn link(
        &mut self,
        bindings: &mut Given,
        accesses: Vec<(String, Access)>,
        catalog: &Catalog,
    ) -> Result<Option<String>> {
        for (field, access) in accesses {
            let who = format!("binding {field}");
            match access {
                Access::Service { name, port } => {
                    let Some(service) = catalog.services.get(&name) else {
                        if let Some(declared) = catalog.named.get(&name) {
                            bail!(
                                "{who} needs Service {name}:{port}, which the Deployment {declared} declares, but nothing adds {declared} to this namespace. Add it with ns.add({declared})"
                            );
                        }
                        return Err(missing(
                            &who,
                            "Service",
                            &format!("{name}:{port}"),
                            &name,
                            catalog.services.keys(),
                            &format!("existing_service({name:?}, {port})"),
                        ));
                    };
                    if port != service.port {
                        bail!(
                            "binding {field} needs {name}:{port}, which serves port {}",
                            service.port
                        );
                    }
                    if let Some(handle) = &service.handle {
                        bindings.target(&field, handle)?;
                        self.dependencies.push(handle.name.clone());
                    }
                }
                // A key defined with secret_key! names an existing Secret.
                Access::SecretKey { name, .. } => {
                    if let Some(source) = catalog.secrets.get(&name) {
                        bindings.target(&field, &source.handle)?;
                    }
                }
                Access::ConfigKey { name, .. } | Access::ConfigMap { name } => {
                    if let Some(source) = config_source(&who, &name, catalog)? {
                        bindings.target(&field, &source.handle)?;
                    }
                }
            }
        }
        let mut config_digests = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for (variable, item) in &self.env {
            match item {
                Variable::Secret { name, key, .. } => {
                    if let Some(source) =
                        key_source("Secret", name, key, catalog.secrets.get(name))?
                        && seen.insert(source.handle.id())
                    {
                        self.dependencies.push(source.handle.name.clone());
                    }
                }
                Variable::Config { name, key } => {
                    let source = config_source(variable, name, catalog)?;
                    if let Some(source) = key_source("ConfigMap", name, key, source)?
                        && seen.insert(source.handle.id())
                    {
                        self.dependencies.push(source.handle.name.clone());
                        config_digests.insert(source.handle.id(), &source.digest);
                    }
                }
                Variable::Plain(_) => (),
            }
        }
        for name in &self.read_maps {
            if let Some(source) = config_source("read_config_map", name, catalog)?
                && seen.insert(source.handle.id())
            {
                self.dependencies.push(source.handle.name.clone());
            }
        }
        if config_digests.is_empty() {
            Ok(None)
        } else {
            Ok(Some(crate::sha(&serde_json::to_vec(&config_digests)?)))
        }
    }

    fn inject(
        &mut self,
        field: &str,
        prefix: &str,
        variable: String,
        source: Variable,
    ) -> Result<()> {
        if !variable.starts_with(prefix)
            || self
                .env
                .insert(variable, source.clone())
                .is_some_and(|old| old != source)
        {
            bail!("invalid or conflicting Kubernetes environment binding for {field}");
        }
        Ok(())
    }
}

fn key_source<'a, R: Resource>(
    kind: &str,
    name: &str,
    key: &str,
    source: Option<&'a crate::namespace::Keys<R>>,
) -> Result<Option<&'a crate::namespace::Keys<R>>> {
    if source.is_some_and(|s| !s.keys.contains(key)) {
        bail!("{kind} {name} has no key {key}");
    }
    Ok(source)
}

/// A managed ConfigMap, nothing for a borrowed one, or an error for a name
/// that the namespace neither declares nor borrows.
fn config_source<'a>(
    who: &str,
    name: &str,
    catalog: &'a Catalog,
) -> Result<Option<&'a crate::namespace::Keys<Object>>> {
    if let Some(source) = catalog.configs.get(name) {
        return Ok(Some(source));
    }
    if catalog.borrowed_configs.contains(name) {
        return Ok(None);
    }
    Err(missing(
        who,
        "ConfigMap",
        name,
        name,
        catalog.configs.keys(),
        &format!("existing_config_map({name:?})"),
    ))
}

/// Say whether an unknown name is probably a typo of something declared in
/// the namespace, or an object that someone else manages.
fn missing<'a>(
    who: &str,
    kind: &str,
    wanted: &str,
    name: &str,
    declared: impl Iterator<Item = &'a String>,
    borrow: &str,
) -> Error {
    let nearest = declared
        .map(|candidate| (distance(candidate, name), candidate))
        .filter(|(d, _)| *d <= 2.min(name.len() / 2))
        .min();
    let unknown =
        format!("{who} needs {kind} {wanted}, which this namespace neither declares nor borrows");
    Error::invalid(match nearest {
        Some((_, candidate)) => format!("{unknown}: did you mean {kind} {candidate}?"),
        None => format!("{unknown}. If another owner manages it, borrow it with {borrow}"),
    })
}

fn distance(a: &str, b: &str) -> usize {
    let b = b.as_bytes();
    let mut row = (0..=b.len()).collect::<Vec<_>>();
    for (i, x) in a.bytes().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let substitute = previous + usize::from(x != *y);
            previous = row[j + 1];
            row[j + 1] = substitute.min(previous + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

#[derive(Clone, PartialEq)]
enum Variable {
    Plain(String),
    Config {
        name: String,
        key: String,
    },
    Secret {
        name: String,
        key: String,
        generated: bool,
    },
}

impl Variable {
    fn render(self, variable: String) -> Value {
        match self {
            Self::Plain(value) => json!({"name":variable,"value":value.replace('$',"$$")}),
            Self::Config { name, key } => {
                json!({"name":variable,"valueFrom":{"configMapKeyRef":{"name":name,"key":key}}})
            }
            Self::Secret { name, key, .. } => {
                json!({"name":variable,"valueFrom":{"secretKeyRef":{"name":name,"key":key}}})
            }
        }
    }
}

/// How often kubelet checks readiness. Deployments wait one more second.
const PROBE_SECONDS: u32 = 2;
const RUNTIME_VOLUME: &str = "spelter-runtime";
const RUNTIME_DIRECTORY: &str = "/run/spelter";

/// A process has no port to probe. It creates a file once what it is
/// given has connected and its code has started, and kubelet checks that
/// file by running the same program.
fn runtime_readiness(template: &mut Value, dev: bool) {
    let container = &mut template["spec"]["containers"][0];
    container["readinessProbe"] = json!({
        "exec":{"command":[crate::image::EXECUTABLE, runtime::READY_PROBE]},
        "periodSeconds": if dev { 1 } else { PROBE_SECONDS },
        "timeoutSeconds": 1
    });
    mount(
        template,
        RUNTIME_VOLUME,
        RUNTIME_DIRECTORY,
        json!({"medium":"Memory","sizeLimit":"1Ki"}),
    );
}

fn mount(template: &mut Value, volume: &str, path: &str, empty_dir: Value) {
    let mounts = &mut template["spec"]["containers"][0]["volumeMounts"];
    if !mounts.is_array() {
        *mounts = json!([]);
    }
    mounts
        .as_array_mut()
        .unwrap()
        .push(json!({"name":volume,"mountPath":path}));
    let volumes = &mut template["spec"]["volumes"];
    if !volumes.is_array() {
        *volumes = json!([]);
    }
    volumes
        .as_array_mut()
        .unwrap()
        .push(json!({"name":volume,"emptyDir":empty_dir}));
}

/// A type's name as a program writes it: each path without its modules,
/// as `Deployment<Redirect>` for `spelter_kubernetes::workload::Deployment<links::redirect::Redirect>`.
pub(crate) fn plain(name: &str) -> String {
    let mut out = String::new();
    let mut word = String::new();
    for c in name.chars().chain([' ']) {
        if c.is_alphanumeric() || c == '_' || c == ':' {
            word.push(c);
            continue;
        }
        out.push_str(word.rsplit("::").next().unwrap_or_default());
        word.clear();
        if c != ' ' {
            out.push(c);
        }
    }
    out
}

/// Pod labels and selectors. The common name label alone is shared with
/// charts and other releases. Spelter's own labels keep their pods out.
fn labels(cx: &Scope, name: &str) -> Value {
    json!({
        "app.kubernetes.io/name":name,
        "spelter.run/stack":label_value(cx.stack()),
        "spelter.run/stage":label_value(cx.stage()),
        "spelter.run/workload":label_value(name),
    })
}

/// A label value of at most 63 characters. Names that do not fit keep a
/// readable prefix and a digest, as dns() does for object names.
fn label_value(value: &str) -> String {
    let valid = value.len() <= 63
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && value
            .bytes()
            .next()
            .is_none_or(|c| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .last()
            .is_none_or(|c| c.is_ascii_alphanumeric());
    if valid {
        return value.to_owned();
    }
    let prefix = value
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(52)
        .collect::<String>();
    let prefix = prefix.trim_matches('-');
    let digest = &crate::sha(value.as_bytes())[..10];
    if prefix.is_empty() {
        digest.to_owned()
    } else {
        format!("{prefix}-{digest}")
    }
}

/// A Deployment around the pod template, with its Service port and probe.
fn rollout(
    rollout: &Rollout,
    port: Option<u16>,
    ready: Option<String>,
    name: &str,
    mut template: Value,
    dev: bool,
) -> Result<Value> {
    let period = if dev { 1 } else { PROBE_SECONDS };
    if let Some(port) = port {
        let container = &mut template["spec"]["containers"][0];
        container["ports"] = json!([{"name":"app","containerPort":port}]);
        let mut probe = if let Some(path) = ready {
            if !path.starts_with('/') {
                bail!("readiness path must start with /");
            }
            json!({"httpGet":{"path":path,"port":"app"}})
        } else {
            json!({"tcpSocket":{"port":"app"}})
        };
        probe["periodSeconds"] = json!(period);
        probe["timeoutSeconds"] = json!(1);
        container["readinessProbe"] = probe;
    } else if ready.is_some() {
        bail!("declare a port for the readiness check");
    }
    // Pod Ready transition timestamps have whole-second precision.
    // Without the extra second, a crashing process can count as
    // available before a single probe interval has elapsed. Local dev
    // sessions trade that extra soak window for faster rollout feedback.
    const MIN_READY: u32 = PROBE_SECONDS + 1;
    if rollout.progress_deadline_seconds <= MIN_READY {
        bail!("progress deadline must exceed {MIN_READY} seconds");
    }
    let min_ready = if dev { 0 } else { MIN_READY };
    let strategy = if rollout.recreate {
        "Recreate"
    } else {
        "RollingUpdate"
    };
    let mut deployment = json!({
        "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":name},
        "spec":{"strategy":{"type":strategy},
            "minReadySeconds":min_ready,"progressDeadlineSeconds":rollout.progress_deadline_seconds,
            "selector":{"matchLabels":template["metadata"]["labels"]},"template":template}
    });
    // Declaring the field makes this stack its owner, and server-side
    // apply then refuses every plan once kubectl or an autoscaler scales.
    match (rollout.replicas, rollout.autoscaled) {
        (Some(_), true) => {
            bail!("autoscaled Deployment {name} cannot also declare replicas")
        }
        (Some(count), false) => deployment["spec"]["replicas"] = json!(count),
        (None, _) => {}
    }
    Ok(deployment)
}

fn job(mut template: Value) -> Value {
    template["spec"]["restartPolicy"] = json!("Never");
    json!({"backoffLimit":1, "template":template})
}

pub(crate) fn job_name(name: &str, template: &Value) -> Result<String> {
    let version = crate::sha(&serde_json::to_vec(template)?);
    Ok(format!(
        "{}-{}",
        &name[..name.len().min(50)],
        &version[..12]
    ))
}
