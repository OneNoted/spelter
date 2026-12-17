use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use spelter::{
    Bindings, Data, Declaration, Given, Handle, Input, Output, Resource, Result, Run, Scope, bail,
};

use crate::{
    Access, Kubernetes, Manifest, Namespace, Object, ObjectAttrs, ObjectProps, Pod,
    manifest::ObjectKind,
    namespace::{Catalog, dns},
};

/// A container reference and, for locally built images, its delivery dependency.
#[derive(Clone)]
pub struct Image {
    pub(crate) reference: String,
    // The local build result is public data. A separate delivery dependency
    // orders the workload after publication without a callback on a resource.
    pub(crate) build: Option<(Output<crate::image::Built>, Output<String>)>,
}

impl Image {
    /// The reference used in the pod, including the digest for Rust images.
    pub fn reference(&self) -> Output<String> {
        match &self.build {
            Some((built, _)) => built.map(|built| built.reference),
            None => Output::literal(self.reference.clone()),
        }
    }

    fn pin(self, name: String, manifest: Manifest) -> Result<Input<Manifest>> {
        let Some((built, _)) = self.build else {
            return Ok(manifest.into());
        };
        let built = built.map(|built| built.reference);
        let cron = manifest.kind() == "CronJob";
        let job = (manifest.kind() == "Job").then(|| {
            let template = manifest.as_json()["spec"]["template"].clone();
            built.try_map(move |reference| {
                let mut template = template.clone();
                template["spec"]["containers"][0]["image"] = json!(reference);
                job_name(&name, &template)
            })
        });
        let mut path = vec!["spec"];
        if cron {
            path.extend(["jobTemplate", "spec"]);
        }
        path.extend(["template", "spec", "containers", "0", "image"]);
        let input = Input::from(manifest).with_output(&path, &built)?;
        match job {
            Some(job) => input.with_output(&["metadata", "name"], &job),
            None => Ok(input),
        }
    }
}

impl From<&str> for Image {
    fn from(reference: &str) -> Self {
        reference.to_owned().into()
    }
}
impl From<String> for Image {
    fn from(reference: String) -> Self {
        Image {
            reference,
            build: None,
        }
    }
}
impl From<&Image> for Image {
    fn from(image: &Image) -> Self {
        image.clone()
    }
}

#[doc(hidden)]
pub struct Server {
    replicas: Option<u32>,
    autoscaled: bool,
    port: Option<u16>,
    ready: Option<String>,
    progress_deadline_seconds: u32,
    recreate: bool,
}
#[doc(hidden)]
pub struct Once;
#[doc(hidden)]
pub struct Schedule(String);

/// A rolling Deployment and, when a port is declared, its internal Service.
pub type Deployment = Workload<Server>;
/// A Job whose name changes with its pod template. Dependents wait for completion.
pub type Job = Workload<Once>;
/// A scheduled Job. Overlapping executions are forbidden by default.
pub type CronJob = Workload<Schedule>;

type Grants = fn(&Scope) -> Result<Given>;

/// A typed Rust process: what its pod connects and runs.
struct Typed {
    name: &'static str,
    port: u16,
    grants: Grants,
    run: fn() -> Run,
}

#[must_use = "pass the workload to namespace.deploy()"]
pub struct Workload<K> {
    id: String,
    image: Image,
    kind: K,
    command: Vec<String>,
    args: Vec<String>,
    env: BTreeMap<String, Variable>,
    cpu: Option<u32>,
    memory: Option<u32>,
    dependencies: Vec<Output<String>>,
    grants: Option<Grants>,
    process: Option<Typed>,
    read_maps: BTreeSet<String>,
    user: Option<i64>,
    writable: bool,
}

impl Deployment {
    /// Serve the exact name and port consumed by a typed service binding.
    pub fn service<S: crate::Endpoint>(image: impl Into<Image>) -> Self {
        Self::new(S::NAME, image).port(S::PORT)
    }

    pub fn new(id: impl Into<String>, image: impl Into<Image>) -> Self {
        Self::make(
            id,
            image,
            Server {
                replicas: None,
                autoscaled: false,
                port: None,
                ready: None,
                progress_deadline_seconds: 120,
                recreate: false,
            },
        )
    }
    /// Own the replica count. Without this, Spelter never declares
    /// `spec.replicas`: Kubernetes starts one pod and `kubectl scale` or
    /// another controller may change the count without causing drift.
    pub fn replicas(mut self, count: u32) -> Self {
        self.kind.replicas = Some(count);
        self
    }
    /// Leave the replica count to a HorizontalPodAutoscaler or another
    /// controller. This drops a count set earlier, for example by
    /// [`Process::configure`](crate::Process::configure). A later
    /// [`replicas`](Self::replicas) call is an error.
    pub fn autoscaled(mut self) -> Self {
        self.kind.replicas = None;
        self.kind.autoscaled = true;
        self
    }
    /// Expose a private ClusterIP Service and check TCP readiness.
    pub fn port(mut self, port: u16) -> Self {
        self.kind.port = Some(port);
        self
    }
    /// Check readiness using GET on the service port.
    pub fn readiness(mut self, path: impl Into<String>) -> Self {
        self.kind.ready = Some(path.into());
        self
    }
    /// How long a rollout may stall before Kubernetes marks it failed.
    /// Must exceed three seconds. By default a rollout has two minutes.
    pub fn progress_deadline_seconds(mut self, seconds: u32) -> Self {
        self.kind.progress_deadline_seconds = seconds;
        self
    }
    /// Shut down old pods before starting new ones (for single writers).
    pub fn recreate(mut self) -> Self {
        self.kind.recreate = true;
        self
    }
}

impl Job {
    pub fn new(id: impl Into<String>, image: impl Into<Image>) -> Self {
        Self::make(id, image, Once)
    }
}

impl CronJob {
    pub fn new(
        id: impl Into<String>,
        image: impl Into<Image>,
        schedule: impl Into<String>,
    ) -> Self {
        Self::make(id, image, Schedule(schedule.into()))
    }
}

impl<K> Workload<K> {
    fn make(id: impl Into<String>, image: impl Into<Image>, kind: K) -> Self {
        Self {
            id: id.into(),
            image: image.into(),
            kind,
            command: vec![],
            args: vec![],
            env: BTreeMap::new(),
            cpu: None,
            memory: None,
            dependencies: vec![],
            grants: None,
            process: None,
            read_maps: BTreeSet::new(),
            user: Some(65532),
            writable: false,
        }
    }

    pub(crate) fn process<P: crate::Process>(mut self) -> Self {
        self.process = Some(Typed {
            name: P::NAME,
            port: P::SERVICE_PORT,
            grants: Given::of::<Pod, P>,
            run: crate::process::run::<P>,
        });
        self
    }

    pub fn bindings<B: Bindings<Pod>>(mut self) -> Self {
        self.grants = Some(Given::of::<Pod, B>);
        self
    }
    pub fn command(mut self, cmd: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.command = cmd.into_iter().map(Into::into).collect();
        self
    }
    /// Arguments for the container's command.
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }
    /// Public configuration. For credentials use secret_key or a binding.
    pub fn env(mut self, key: &str, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), Variable::Plain(value.into()));
        self
    }
    /// Supply a typed key to a third-party image, e.g.
    /// `.secret::<DatabasePassword>("POSTGRES_PASSWORD")`.
    pub fn secret<S: crate::SecretKey>(mut self, variable: &str) -> Self {
        self.env.insert(
            variable.into(),
            Variable::Secret {
                name: S::NAME.into(),
                key: S::KEY.into(),
                generated: S::GENERATED,
            },
        );
        self
    }
    /// Borrow an existing Secret by name. No Secret is created or adopted.
    pub fn secret_key(mut self, variable: &str, name: &str, key: &str) -> Self {
        self.env.insert(
            variable.into(),
            Variable::Secret {
                name: name.into(),
                key: key.into(),
                generated: false,
            },
        );
        self
    }
    pub fn config_key(mut self, variable: &str, name: &str, key: &str) -> Self {
        self.env.insert(
            variable.into(),
            Variable::Config {
                name: name.into(),
                key: key.into(),
            },
        );
        self
    }
    /// Allow a single GET on a named ConfigMap via the Kubernetes API.
    /// A pod using only config_key or secret_key needs no API token.
    pub fn read_config_map(mut self, name: &str) -> Self {
        self.read_maps.insert(name.into());
        self
    }
    pub fn after(mut self, dependency: &Handle<Object>) -> Self {
        self.dependencies.push(dependency.name.clone());
        self
    }
    /// CPU request in millicores.
    pub fn cpu_millis(mut self, millis: u32) -> Self {
        self.cpu = Some(millis);
        self
    }
    /// Memory request and limit in MiB.
    pub fn memory_mib(mut self, mib: u32) -> Self {
        self.memory = Some(mib);
        self
    }
    /// Use the UID configured by an existing non-root image.
    pub fn run_as(mut self, uid: u32) -> Self {
        self.user = Some(uid.into());
        self
    }
    /// For third-party images that write to their container filesystem.
    pub fn writable_root(mut self) -> Self {
        self.writable = true;
        self
    }
}

impl<K> Workload<K> {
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

fn key_source<'a, R: spelter::Resource>(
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
) -> spelter::Error {
    let nearest = declared
        .map(|candidate| (distance(candidate, name), candidate))
        .filter(|(d, _)| *d <= 2.min(name.len() / 2))
        .min();
    let unknown =
        format!("{who} needs {kind} {wanted}, which this namespace neither declares nor borrows");
    spelter::Error::invalid(match nearest {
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

/// The graph nodes produced by one declaration.
pub struct Deployed {
    pub workload: Handle<Object>,
    pub service: Option<Handle<Object>>,
    name: String,
    namespace: String,
    port: Option<u16>,
}

impl Deployed {
    pub fn name(&self) -> &str {
        &self.name
    }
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

mod sealed {
    use serde_json::Value;
    use spelter::Result;
    pub trait Spec {
        fn render(self, name: &str, template: Value) -> Result<(Value, Option<u16>)>;
        /// The port of the Service that a Deployment exposes.
        fn port(&self) -> Option<u16> {
            None
        }
        /// A long-running process with no network check to answer.
        fn reports_ready(&self) -> bool {
            false
        }
    }
}

/// How often kubelet checks readiness. Deployments wait one more second.
const PROBE_SECONDS: u32 = 2;
const RUNTIME_VOLUME: &str = "spelter-runtime";
const RUNTIME_DIRECTORY: &str = "/run/spelter";

/// A typed worker has no port to probe. Its Spelter runtime creates a file
/// after the bindings connect and the process has started, and kubelet
/// checks that file by running the same executable.
fn runtime_readiness(template: &mut Value) {
    let container = &mut template["spec"]["containers"][0];
    container["readinessProbe"] = json!({
        "exec":{"command":[crate::image::EXECUTABLE, crate::process::READY_PROBE]},
        "periodSeconds":PROBE_SECONDS,"timeoutSeconds":1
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

impl sealed::Spec for Server {
    fn reports_ready(&self) -> bool {
        self.port.is_none()
    }

    fn port(&self) -> Option<u16> {
        self.port
    }

    fn render(self, name: &str, mut template: Value) -> Result<(Value, Option<u16>)> {
        if let Some(port) = self.port {
            if port == 0 {
                bail!("service port must not be zero");
            }
            let container = &mut template["spec"]["containers"][0];
            container["ports"] = json!([{"name":"app","containerPort":port}]);
            let mut probe = if let Some(path) = self.ready {
                if !path.starts_with('/') {
                    bail!("readiness path must start with /");
                }
                json!({"httpGet":{"path":path,"port":"app"}})
            } else {
                json!({"tcpSocket":{"port":"app"}})
            };
            probe["periodSeconds"] = json!(PROBE_SECONDS);
            probe["timeoutSeconds"] = json!(1);
            container["readinessProbe"] = probe;
        } else if self.ready.is_some() {
            bail!("declare a port for the readiness check");
        }
        // Pod Ready transition timestamps have whole-second precision.
        // Without the extra second, a crashing process can count as
        // available before a single probe interval has elapsed.
        const MIN_READY: u32 = PROBE_SECONDS + 1;
        if self.progress_deadline_seconds <= MIN_READY {
            bail!("progress deadline must exceed {MIN_READY} seconds");
        }
        let strategy = if self.recreate {
            "Recreate"
        } else {
            "RollingUpdate"
        };
        let mut deployment = json!({
            "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":name},
            "spec":{"strategy":{"type":strategy},
                "minReadySeconds":MIN_READY,"progressDeadlineSeconds":self.progress_deadline_seconds,
                "selector":{"matchLabels":template["metadata"]["labels"]},"template":template}
        });
        // Declaring the field makes this stack its owner, and server-side
        // apply then refuses every plan once kubectl or an autoscaler scales.
        match (self.replicas, self.autoscaled) {
            (Some(_), true) => {
                bail!("autoscaled Deployment {name} cannot also declare replicas")
            }
            (Some(count), false) => deployment["spec"]["replicas"] = json!(count),
            (None, _) => {}
        }
        Ok((deployment, self.port))
    }
}

fn job(mut template: Value) -> Value {
    template["spec"]["restartPolicy"] = json!("Never");
    json!({"backoffLimit":1, "template":template})
}

fn job_name(name: &str, template: &Value) -> Result<String> {
    let version = crate::sha(&serde_json::to_vec(template)?);
    Ok(format!(
        "{}-{}",
        &name[..name.len().min(50)],
        &version[..12]
    ))
}

impl sealed::Spec for Once {
    fn render(self, name: &str, template: Value) -> Result<(Value, Option<u16>)> {
        let spec = job(template);
        let name = job_name(name, &spec["template"])?;
        Ok((
            json!({"apiVersion":"batch/v1","kind":"Job","metadata":{"name":name},"spec":spec}),
            None,
        ))
    }
}
impl sealed::Spec for Schedule {
    fn render(self, name: &str, template: Value) -> Result<(Value, Option<u16>)> {
        if name.len() > 52 {
            bail!("CronJob name must fit in 52 characters");
        }
        Ok((
            json!({
                "apiVersion":"batch/v1","kind":"CronJob","metadata":{"name":name},
                "spec":{"schedule":self.0,"concurrencyPolicy":"Forbid","jobTemplate":{"spec":job(template)}}
            }),
            None,
        ))
    }
}

/// What completing a workload needs besides the workload.
struct Assembly<'a> {
    namespace: &'a Namespace,
    scope: &'a Scope,
    name: &'a str,
    runtime_ready: bool,
}

impl Assembly<'_> {
    fn complete<K: sealed::Spec>(
        self,
        mut app: Workload<K>,
        mut bindings: Given,
        accesses: Vec<(String, Access)>,
        catalog: &Catalog,
    ) -> Result<()> {
        let name = self.name;
        let config_digest = app.link(&mut bindings, accesses, catalog)?;
        let env = app
            .env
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
        let mut container = json!({
            "name":name,"image":app.image.reference,"imagePullPolicy":"IfNotPresent",
            "securityContext":{"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":!app.writable,
                "capabilities":{"drop":["ALL"]}}
        });
        if !env.is_empty() {
            container["env"] = json!(env);
        }
        if !app.command.is_empty() {
            container["command"] = json!(app.command);
        }
        if !app.args.is_empty() {
            container["args"] = json!(app.args);
        }
        if let Some(cpu) = app.cpu {
            container["resources"]["requests"]["cpu"] = json!(format!("{cpu}m"));
        }
        if let Some(mem) = app.memory {
            let amount = json!(format!("{mem}Mi"));
            container["resources"]["requests"]["memory"] = amount.clone();
            container["resources"]["limits"]["memory"] = amount;
        }
        let mut template = json!({
            "metadata":{"labels":labels(self.scope, name)},
            "spec":{"serviceAccountName":name,"automountServiceAccountToken":!app.read_maps.is_empty(),
                "enableServiceLinks":false,"securityContext":{"runAsNonRoot":true,
                    "runAsUser":app.user,"seccompProfile":{"type":"RuntimeDefault"}},
                "containers":[container]}
        });
        if let Some(digest) = config_digest {
            template["metadata"]["annotations"]["spelter.run/config"] = json!(digest);
        }
        // Programs and libraries write temporary files. The root stays
        // read-only, and the scratch space goes with the pod.
        mount(&mut template, "tmp", "/tmp", json!({}));
        if self.runtime_ready {
            runtime_readiness(&mut template);
        }
        let (manifest, _) = app.kind.render(name, template)?;
        let manifest = self.namespace.manifest("Workload", manifest)?;
        let manifest = app.image.pin(name.to_owned(), manifest)?;
        let mut dependencies = app.dependencies;
        if let Some(parent) = &self.namespace.parent {
            dependencies.push(parent.name.clone());
        }
        let mut running = Running::new(app.process.map(|process| process.run));
        running.declaration.set("manifest", manifest);
        running
            .declaration
            .set("after", Input::<Vec<String>>::list(dependencies));
        running.declaration.bind(bindings);
        self.scope.add(running);
        Ok(())
    }
}

impl Namespace {
    /// Expand a typed workload into visible, separately managed objects.
    ///
    /// The ConfigMaps, Secrets and Services that the workload binds may be
    /// declared before or after it. The workload itself is completed once
    /// the program has finished ([`Scope::on_settle`]).
    #[track_caller]
    pub fn deploy<K: sealed::Spec + Send + 'static>(
        &self,
        mut app: Workload<K>,
    ) -> Result<Deployed> {
        let name = dns(&app.id);
        // A workload completed at the settle step keeps the caller's source location.
        let scope = crate::namespace::at_caller(&self.cx.scope(&app.id));
        if app.user.is_none_or(|uid| uid <= 0) {
            bail!("workloads must use a non-root UID");
        }
        if app.image.reference.trim().is_empty() {
            bail!("missing container image for {name}");
        }
        if let Some((_, delivered)) = &app.image.build {
            app.dependencies.push(delivered.clone());
        }

        let bindings = match &app.process {
            Some(process) => {
                if app.grants.is_some() || !app.command.is_empty() {
                    bail!("typed process {name} supplies its own command and bindings");
                }
                (process.grants)(&self.cx)?
            }
            None => app
                .grants
                .map(|grant| grant(&self.cx))
                .transpose()?
                .unwrap_or_default(),
        };
        let accesses = app.request(&bindings, self)?;
        let port = app.kind.port();
        if port == Some(0) {
            bail!("service port must not be zero");
        }
        if let Some(server) = &app.process
            && server.port != 0
            && port != Some(server.port)
        {
            bail!(
                "Server {} requires a Deployment on port {}",
                server.name,
                server.port
            );
        }
        // Only an image built here is known to be this program, at /app.
        let runtime_ready =
            app.process.is_some() && app.image.build.is_some() && app.kind.reports_ready();
        if runtime_ready {
            app.env.insert(
                crate::process::READY_FILE.into(),
                Variable::Plain(format!("{RUNTIME_DIRECTORY}/ready")),
            );
        }
        let account = self.add(
            &scope,
            "Account",
            json!({
                "apiVersion":"v1","kind":"ServiceAccount","metadata":{"name":name},
                "automountServiceAccountToken":false
            }),
            vec![],
        )?;
        app.dependencies.push(account.name.clone());
        if !app.read_maps.is_empty() {
            let role = self.add(&scope, "Role", json!({
                "apiVersion":"rbac.authorization.k8s.io/v1","kind":"Role","metadata":{"name":name},
                "rules":[{"apiGroups":[""],"resources":["configmaps"],"resourceNames":app.read_maps,"verbs":["get"]}]
            }),vec![])?;
            let binding = self.add(&scope,"RoleBinding",json!({
                "apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding","metadata":{"name":name},
                "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"Role","name":name},
                "subjects":[{"kind":"ServiceAccount","name":name,"namespace":self.name}]
            }),vec![account.name.clone(),role.name.clone()])?;
            app.dependencies.push(binding.name.clone());
        }
        // Declared once the namespace is complete. The stack checks that
        // a declaration with this ID exists when it collects the program.
        let workload = scope.reference::<Object>("Workload");
        if app.process.is_some() {
            // The pod runs this program, which finds its code by this ID.
            for (variable, value) in [
                (spelter::FUNCTION_ENV, workload.id()),
                (spelter::STAGE_ENV, self.cx.stage()),
            ] {
                app.env
                    .insert(variable.into(), Variable::Plain(value.to_owned()));
            }
        }
        let service = if let Some(port) = port {
            let service = self.add(&scope, "Service", json!({
                "apiVersion":"v1","kind":"Service","metadata":{"name":name},
                "spec":{"selector":labels(&self.cx, &name),"ports":[{"name":"app","port":port,"targetPort":"app"}]}
            }), vec![workload.name.clone()])?;
            let mut catalog = self.catalog.lock().unwrap();
            if catalog
                .services
                .get(&name)
                .is_some_and(|s| s.handle.is_none())
            {
                bail!("Service {name} was already declared as borrowed");
            }
            catalog.services.insert(
                name.clone(),
                crate::namespace::Service {
                    port,
                    handle: Some(service.clone()),
                },
            );
            Some(service)
        } else {
            None
        };
        let (ns, id) = (self.clone(), name.clone());
        self.cx.on_settle(move || {
            if scope.is_runtime() {
                // The pod needs only the code. Its object is the deployer's.
                scope.add(Running::new(app.process.map(|process| process.run)));
                return Ok(());
            }
            let assembled = Assembly {
                namespace: &ns,
                scope: &scope,
                name: &id,
                runtime_ready,
            };
            let catalog = ns.catalog.lock().unwrap();
            assembled.complete(app, bindings, accesses, &catalog)
        });
        Ok(Deployed {
            workload,
            service,
            name,
            namespace: self.name.clone(),
            port,
        })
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
        if target.namespace != self.name || class.is_empty() || host.is_empty() {
            bail!("Ingress {id} needs a class, a host and a Service in the same namespace");
        }
        self.add(
            &self.cx,
            id,
            json!({
                "apiVersion":"networking.k8s.io/v1","kind":"Ingress","metadata":{"name":dns(id)},
                "spec":{"ingressClassName":class,"rules":[{"host":host,"http":{"paths":[{
                    "path":"/","pathType":"Prefix",
                    "backend":{"service":{"name":target.name,"port":{"number":port}}}
                }]}}]}
            }),
            vec![service.name.clone()],
        )
    }
}

/// A workload's object, and when it is a typed process, the code its pod
/// runs. Its ID is the one the provider gives the pod in `SPELTER_FUNCTION`.
struct Running {
    declaration: Declaration,
    run: Option<fn() -> Run>,
}

impl Running {
    fn new(run: Option<fn() -> Run>) -> Self {
        Running {
            declaration: Declaration::new("Workload"),
            run,
        }
    }
}

impl Resource for Running {
    const TYPE: &'static str = Object::TYPE;
    const ORIGIN: &'static str = Object::ORIGIN;
    type Props = ObjectProps;
    type Secrets = ();
    type Attrs = ObjectAttrs;
    type Provider = Kubernetes;

    fn declaration(&self) -> &Declaration {
        &self.declaration
    }

    fn declaration_mut(&mut self) -> &mut Declaration {
        &mut self.declaration
    }

    fn secrets(_: Data) -> Result<()> {
        Ok(())
    }

    fn run(self) -> Option<Run> {
        self.run.map(|run| run())
    }
}

impl ObjectKind for Running {}
