use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use spelter::{Artifact, Error, Found, Identity, NameOptions, Result};

use crate::ai::Fixtures;
use crate::binding::{
    Allow, Allowed, BUILD_VAR, Binding, Delivery, ONLINE_VAR, QUEUES_VAR, Secrets, queue_handlers,
    tail_consumers,
};
use crate::container::ImageSource;
use crate::d1::Migrations;
use crate::worker::WorkerProps;

tokio::task_local! {
    pub(crate) static ROOT: PathBuf;
}

pub(crate) fn root() -> PathBuf {
    if let Ok(root) = ROOT.try_with(Clone::clone) {
        return root;
    }
    std::env::var_os("SPELTER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".spelter"))
}

pub(crate) fn worker_config(root: &Path, name: impl AsRef<Path>) -> PathBuf {
    root.join("workers").join(name).join("wrangler.json")
}

fn dev_vars_temp(config: &Path) -> PathBuf {
    dev_vars(config).with_extension("tmp")
}

/// Where local Wrangler reads a Worker's secrets: `.dev.vars` beside its
/// configuration, as Wrangler 4 looks for it (`getVarsForDev`) and
/// <https://developers.cloudflare.com/workers/configuration/secrets/#local-development-with-secrets>
/// says.
fn dev_vars(config: &Path) -> PathBuf {
    config.with_file_name(".dev.vars")
}

const DEV_VARS_HEADER: &str =
    "# The secrets of this Worker in local development, written by Spelter. Do not edit.\n";

/// The [dotenv parser](https://github.com/motdotla/dotenv/blob/v16.3.1/lib/main.js#L18-L41) Wrangler uses keeps everything inside single quotes or
/// backticks, and turns `\n` and `\r` inside double quotes into line breaks.
fn dev_vars_body(secrets: &Secrets) -> Result<String> {
    let mut body = String::new();
    for (name, secret) in secrets {
        let value = secret.expose();
        // The parser turns every `\r\n` and `\r` in the file into `\n`
        // before it reads a line, quoted or not.
        // https://github.com/motdotla/dotenv/blob/v16.3.1/lib/main.js#L18-L22
        if value.contains('\r') {
            return Err(Error::invalid(format!(
                "the secret {name} holds a carriage return, which local Wrangler reads from a .dev.vars file as a line break; local development cannot give the Worker this value exactly"
            )));
        }
        let quote = ['\'', '`', '"']
            .into_iter()
            .find(|quote| {
                !value.contains(*quote)
                    && (*quote != '"' || !(value.contains("\\n") || value.contains("\\r")))
            })
            .ok_or_else(|| {
                Error::invalid(format!(
                    "the secret {name} holds every kind of quote, and local Wrangler cannot read it back from a .dev.vars file"
                ))
            })?;
        body.push_str(&format!("{name}={quote}{value}{quote}\n"));
    }
    Ok(body)
}

struct DevVars {
    salt: String,
    body: String,
}

impl DevVars {
    fn new(path: &Path, secrets: &Secrets) -> Result<Option<Self>> {
        if secrets.is_empty() {
            return Ok(None);
        }
        let body = dev_vars_body(secrets)?;
        if let Some(kept) = read_if_present(path)?.and_then(|bytes| Self::parse(&bytes))
            && kept.body == body
        {
            return Ok(Some(kept));
        }
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|error| Error::msg(error.to_string()))?;
        let salt = salt.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Some(DevVars { salt, body }))
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let rest = std::str::from_utf8(bytes)
            .ok()?
            .strip_prefix(DEV_VARS_HEADER)?;
        let (salt, body) = rest.strip_prefix("# ")?.split_once('\n')?;
        Some(DevVars {
            salt: salt.to_owned(),
            body: body.to_owned(),
        })
    }

    fn bytes(&self) -> Vec<u8> {
        format!("{DEV_VARS_HEADER}# {}\n{}", self.salt, self.body).into_bytes()
    }
}

fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    fs::create_dir_all(path.parent().unwrap())?;
    let temp = path.with_extension("tmp");
    let _ = fs::remove_file(&temp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&temp)?.write_all(bytes)?;
    fs::rename(temp, path)?;
    Ok(())
}

fn kept_secret_in(root: &Path, store: &str, name: &str) -> Result<PathBuf> {
    for part in [store, name] {
        if part.is_empty() || part.contains(['/', '\\']) || part.starts_with('.') {
            return Err(Error::invalid(format!(
                "{part:?} cannot name a Secrets Store secret in local development"
            )));
        }
    }
    let kept = std::path::absolute(root)?
        .join("local")
        .join("secrets-store");
    owner_only(&kept)?;
    Ok(kept.join(store).join(name))
}

pub(crate) fn keep_secret(store: &str, name: &str, value: &str) -> Result<()> {
    if value.contains(['\n', '\r']) {
        return Err(Error::invalid(format!(
            "the Secrets Store secret {name} holds a line break, and local Wrangler takes a value only up to the first; local development cannot give the Worker this value exactly"
        )));
    }
    write_private(&kept_secret_in(&root(), store, name)?, value.as_bytes())
}

pub(crate) fn forget_secret(store: &str, name: &str) -> Result<()> {
    remove(&kept_secret_in(&root(), store, name)?)
}

fn connection_in(root: &Path, id: &str) -> Result<PathBuf> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Error::invalid(format!(
            "{id:?} cannot name a Hyperdrive configuration in local development"
        )));
    }
    let kept = std::path::absolute(root)?
        .join("local")
        .join("hyperdrive-connections");
    owner_only(&kept)?;
    Ok(kept.join(id))
}

pub(crate) fn keep_connection(id: &str, connection: &str) -> Result<()> {
    write_private(&connection_in(&root(), id)?, connection.as_bytes())?;
    connect_workers(&root())
}

pub(crate) fn forget_connection(id: &str) -> Result<()> {
    remove(&connection_in(&root(), id)?)?;
    connect_workers(&root())
}

// Local Wrangler takes a Hyperdrive connection string from the environment, which it loads from the .env file where it runs.
// https://developers.cloudflare.com/hyperdrive/configuration/local-development/
fn connect_workers(root: &Path) -> Result<()> {
    let workers = std::path::absolute(root)?.join("workers");
    let dirs: Vec<PathBuf> = match fs::read_dir(&workers) {
        Ok(entries) => entries
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| p.is_dir())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut stages: BTreeMap<String, Vec<(PathBuf, Value)>> = BTreeMap::new();
    for dir in dirs {
        let Some(bytes) = read_if_present(&dir.join("wrangler.json"))? else {
            continue;
        };
        let config: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let stage = config["vars"]["SPELTER_STAGE"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        stages.entry(stage).or_default().push((dir, config));
    }
    for workers in stages.values() {
        connect_stage(root, workers)?;
    }
    Ok(())
}

const CONNECTION: &str = "CLOUDFLARE_HYPERDRIVE_LOCAL_CONNECTION_STRING_";

fn connect_stage(root: &Path, workers: &[(PathBuf, Value)]) -> Result<()> {
    let mut bound: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (_, config) in workers {
        let worker = config["name"].as_str().unwrap_or_default().to_owned();
        for binding in config["hyperdrive"].as_array().into_iter().flatten() {
            let name = binding["binding"].as_str().unwrap_or_default().to_owned();
            let id = binding["id"].as_str().unwrap_or_default().to_owned();
            match bound.get(&name) {
                Some((other, by)) if *other != id => {
                    return Err(Error::invalid(format!(
                        "local Wrangler gives every Worker of a dev session one database per binding name, and the Workers {by} and {worker} bind {name} to different Hyperdrive configurations; give one of them another name"
                    )));
                }
                _ => drop(bound.insert(name, (id, worker.clone()))),
            }
        }
    }
    let mut env = String::new();
    for (name, (id, _)) in &bound {
        if let Some(connection) = read_if_present(&connection_in(root, id)?)? {
            let connection = String::from_utf8_lossy(&connection);
            env.push_str(&format!("{CONNECTION}{name}={connection}\n"));
        }
    }
    for (dir, _) in workers {
        let path = dir.join(".env");
        let theirs = read_if_present(&path)?.filter(|held| !spelters_env(held));
        match (theirs, env.is_empty()) {
            (Some(_), true) => {}
            (Some(_), false) => {
                return Err(Error::invalid(format!(
                    "{} holds lines Spelter did not write, and local Wrangler would read them for every Worker of the dev session; move them elsewhere so Spelter can write the Hyperdrive connections there",
                    path.display()
                )));
            }
            (None, true) => remove(&path)?,
            (None, false) => write_private(&path, env.as_bytes())?,
        }
    }
    Ok(())
}

fn spelters_env(held: &[u8]) -> bool {
    String::from_utf8_lossy(held)
        .lines()
        .all(|line| line.is_empty() || line.starts_with(CONNECTION))
}

fn owner_only(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) fn kept_secret(root: &Path, store: &str, name: &str) -> Result<Option<Vec<u8>>> {
    read_if_present(&kept_secret_in(root, store, name)?)
}

fn flags_in(root: &Path, app: &str) -> Result<PathBuf> {
    if app.is_empty() || !app.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(Error::invalid(format!(
            "{app:?} cannot name an app of flags in local development"
        )));
    }
    let kept = std::path::absolute(root)?.join("local").join("flag-values");
    Ok(kept.join(app))
}

pub(crate) fn keep_flag(app: &str, key: &str, flag: &Value) -> Result<()> {
    let flag = serde_json::to_vec(flag)?;
    write_private(&flags_in(&root(), app)?.join(key), &flag)
}

pub(crate) fn forget_flag(app: &str, key: &str) -> Result<()> {
    remove(&flags_in(&root(), app)?.join(key))
}

/// The flags declared in the app, each as [`keep_flag`] was given it.
pub(crate) fn kept_flags(root: &Path, app: &str) -> Result<Vec<Value>> {
    let mut flags = Vec::new();
    let kept = match fs::read_dir(flags_in(root, app)?) {
        Ok(kept) => kept,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(flags),
        Err(e) => return Err(e.into()),
    };
    for flag in kept {
        flags.push(serde_json::from_slice(&fs::read(flag?.path())?)?);
    }
    Ok(flags)
}

pub(crate) fn name(identity: Identity<'_>) -> String {
    identity.physical_name_with(&NameOptions::default().lowercase().max_length(60))
}

pub(crate) fn id(name: &str) -> String {
    Artifact::content_digest(name)[..32].to_owned()
}

#[derive(Serialize, Deserialize)]
struct Record<A> {
    owner: String,
    attrs: A,
}

fn owner(identity: Identity<'_>) -> String {
    format!(
        "{}/{}/{}",
        identity.stack, identity.stage, identity.instance
    )
}

fn record_path(kind: &str, identity: Identity<'_>) -> Result<PathBuf> {
    Ok(std::path::absolute(root())?
        .join("local")
        .join(kind)
        .join(format!("{}.json", name(identity))))
}

pub(crate) fn observe<A: DeserializeOwned>(
    kind: &str,
    identity: Identity<'_>,
) -> Result<Option<Found<A>>> {
    let path = record_path(kind, identity)?;
    let Some(bytes) = read_if_present(&path)? else {
        return Ok(None);
    };
    let record: Record<A> = serde_json::from_slice(&bytes)
        .map_err(|_| Error::invalid(format!("{} is not a local record", path.display())))?;
    let mut owner = record.owner.rsplitn(3, '/').map(str::to_owned);
    let (instance, stage, stack) = (owner.next(), owner.next(), owner.next());
    let evidence = spelter::Evidence {
        mark: spelter::Mark {
            stack,
            stage,
            instance,
            ..spelter::Mark::default()
        },
        writes: spelter::Marks {
            id: false,
            ..spelter::Marks::ALL
        },
        ..spelter::Evidence::default()
    };
    Ok(Some(Found::new(record.attrs, evidence)))
}

pub(crate) fn apply<A: Serialize>(kind: &str, identity: Identity<'_>, attrs: &A) -> Result<()> {
    let path = record_path(kind, identity)?;
    write_atomic(
        &path,
        &serde_json::to_vec_pretty(&Record {
            owner: owner(identity),
            attrs,
        })?,
    )
}

pub(crate) fn delete(kind: &str, identity: Identity<'_>) -> Result<()> {
    remove(&record_path(kind, identity)?)
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    let temp = path.with_extension("tmp");
    fs::write(&temp, bytes)?;
    fs::rename(temp, path)?;
    Ok(())
}

pub(crate) struct LocalWorker {
    pub(crate) name: String,
    pub(crate) config: PathBuf,
    bytes: Vec<u8>,
    main: Main,
    secrets: Option<DevVars>,
}

enum Main {
    SelfContained(PathBuf),
    ImportsModule { path: PathBuf, source: String },
}

impl Main {
    fn source(&self) -> Option<&[u8]> {
        match self {
            Main::SelfContained(_) => None,
            Main::ImportsModule { source, .. } => Some(source.as_bytes()),
        }
    }

    fn configure(&self, document: &mut Value) {
        match self {
            Main::SelfContained(module) => {
                document["main"] = json!(module);
                document["no_bundle"] = json!(true);
                document["rules"] = json!([
                    {"type": "ESModule", "globs": ["**/*.js", "**/*.mjs"]},
                    {"type": "CompiledWasm", "globs": ["**/*.wasm"], "fallthrough": false},
                ]);
            }
            Main::ImportsModule { path, .. } => document["main"] = json!(path),
        }
    }
}

fn imports_module(config: &Value) -> bool {
    config["main"]
        .as_str()
        .is_some_and(|main| main.ends_with("/entry.js"))
}

pub(crate) struct OnDisk {
    pub(crate) name: Option<String>,
    pub(crate) digest: String,
    pub(crate) fixtures: Option<String>,
}

pub(crate) fn package() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn fixtures_path() -> Result<Option<PathBuf>> {
    fixtures_in(&package())
}

pub(crate) fn fixtures_in(package: &Path) -> Result<Option<PathBuf>> {
    if let Some(path) = std::env::var_os("SPELTER_AI_FIXTURES") {
        return Ok(Some(path.into()));
    }
    let path = package.join("ai.fixtures.json");
    Ok(path.try_exists()?.then_some(path))
}

#[derive(Default, Serialize)]
struct StandIns {
    ai: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    private: Vec<String>,
    searches: Vec<String>,
    indexes: Vec<String>,
}

impl StandIns {
    fn is_empty(&self) -> bool {
        self.ai.is_none()
            && self.media.is_none()
            && self.private.is_empty()
            && self.searches.is_empty()
            && self.indexes.is_empty()
    }
}

fn listed(document: &mut serde_json::Map<String, Value>, key: &str, entry: Value) {
    if let Value::Array(list) = document.entry(key).or_insert_with(|| json!([])) {
        list.push(entry);
    }
}

pub(crate) fn bindings(allow: Vec<Allow>) -> Result<(BTreeMap<String, Binding>, Vec<Delivery>)> {
    let mut bindings = BTreeMap::new();
    let mut deliveries = Vec::new();
    for entry in allow {
        match entry {
            Allow::Binding(Allowed { name, binding }) => {
                if let Some(previous) = bindings.insert(name.clone(), binding.clone())
                    && previous != binding
                {
                    return Err(Error::invalid(format!(
                        "two capabilities need the binding {name} for different things; rename one of the declarations"
                    )));
                }
            }
            Allow::Delivery(delivery) => {
                if !deliveries.contains(&delivery) {
                    deliveries.push(delivery);
                }
            }
            Allow::After(_) => {}
        }
    }
    Ok((bindings, deliveries))
}

pub(crate) fn check_signed(
    given: &BTreeMap<String, spelter_core::Given<spelter_core::Veil>>,
) -> Result<()> {
    use spelter_core::Tree;
    for (path, given) in given {
        let Tree::List(allow) = &given.allow else {
            continue;
        };
        let provider = allow.iter().find_map(|allow| match allow {
            Tree::Map(fields) => match (fields.get("type")?, fields.get("provider")?) {
                (Tree::String(kind), Tree::String(to)) if kind == "federated_credential" => {
                    Some(to)
                }
                _ => None,
            },
            _ => None,
        });
        let Some(provider) = provider else {
            continue;
        };
        let on = match given.on.is_empty() {
            true => String::new(),
            false => format!(" on {}", given.on.join(", ")),
        };
        return Err(Error::invalid(format!(
            "the field `{path}` ({}{on}) reaches {provider} as this Worker, and Cloudflare signs that only for a deployed Worker; local development cannot run it. Give the handler the field's form in memory in a native test",
            given.capability
        )));
    }
    Ok(())
}

impl LocalWorker {
    pub(crate) fn new(
        identity: Identity<'_>,
        props: &WorkerProps,
        allow: Vec<Allow>,
        secrets: &Secrets,
    ) -> Result<Self> {
        let worker = name(identity);
        let config = worker_config(&std::path::absolute(root())?, &worker);
        let secrets = DevVars::new(&dev_vars(&config), secrets)?;
        let (bindings, deliveries) = bindings(allow)?;
        if !props.module.path.join("index.js").is_file() || !props.module.is_current()? {
            return Err(Error::invalid(
                "the Worker module is missing or changed since it was built. Plan again",
            ));
        }
        let mut vars = BTreeMap::new();
        vars.insert("SPELTER_FUNCTION".to_owned(), identity.id.to_owned());
        vars.insert("SPELTER_STAGE".to_owned(), identity.stage.to_owned());
        if let Some(queues) = queue_handlers(&deliveries) {
            vars.insert(QUEUES_VAR.to_owned(), queues);
        }
        let bound = (bindings.values()).any(|b| {
            matches!(
                b,
                Binding::DurableObjectNamespace { .. }
                    | Binding::Service {
                        entrypoint: Some(_),
                        ..
                    }
            )
        });
        if bound || !props.classes.is_empty() || !props.entrypoints.is_empty() {
            vars.insert(BUILD_VAR.to_owned(), props.module.digest.clone());
        }
        if !props.online.is_empty() {
            vars.insert(ONLINE_VAR.to_owned(), serde_json::to_string(&props.online)?);
        }
        let (mut kv, mut d1, mut r2, mut producers, mut services, mut objects) =
            (vec![], vec![], vec![], vec![], vec![], vec![]);
        let mut flows: Vec<Value> = Vec::new();
        let mut stand_ins = StandIns::default();
        let mut optional = serde_json::Map::new();
        let mut files = None;
        for (name, binding) in &bindings {
            match binding {
                Binding::PlainText { text } => {
                    vars.insert(name.clone(), text.clone());
                }
                Binding::KvNamespace { namespace_id } => {
                    kv.push(json!({"binding": name, "id": namespace_id}));
                }
                Binding::D1 { database_id } => {
                    d1.push(json!({"binding": name, "database_id": database_id, "database_name": database_id}));
                }
                Binding::R2Bucket { bucket_name } => {
                    r2.push(json!({"binding": name, "bucket_name": bucket_name}));
                }
                Binding::Queue { queue_name } => {
                    producers.push(json!({"binding": name, "queue": queue_name}));
                }
                Binding::Service {
                    service,
                    entrypoint,
                } => {
                    let mut binding = json!({"binding": name, "service": service});
                    if let Some(entrypoint) = entrypoint {
                        binding["entrypoint"] = json!(entrypoint);
                    }
                    services.push(binding);
                }
                Binding::DurableObjectNamespace {
                    class_name,
                    script_name,
                } => {
                    let mut binding = json!({"name": name, "class_name": class_name});
                    if let Some(script) = script_name {
                        binding["script_name"] = json!(script);
                    }
                    objects.push(binding);
                }
                Binding::Workflow {
                    workflow_name,
                    class_name,
                    script_name,
                } => {
                    let host = script_name.as_deref().unwrap_or(&worker);
                    let named = crate::workflows::named(host, workflow_name);
                    let mut flow =
                        json!({"name": named, "binding": name, "class_name": class_name});
                    if let Some(script) = script_name {
                        flow["script_name"] = json!(script);
                    }
                    flows.push(flow);
                }
                Binding::Ratelimit {
                    namespace_id,
                    simple,
                } => listed(
                    &mut optional,
                    "ratelimits",
                    json!({"name": name, "namespace_id": namespace_id, "simple": simple}),
                ),
                Binding::FederatedCredential { provider, .. } => {
                    return Err(Error::invalid(format!(
                        "local development cannot run the binding {name}, which reaches {provider} as this Worker"
                    )));
                }
                Binding::MtlsCertificate { certificate_id, .. } => listed(
                    &mut optional,
                    "mtls_certificates",
                    json!({"binding": name, "certificate_id": certificate_id}),
                ),
                Binding::AnalyticsEngine { dataset } => listed(
                    &mut optional,
                    "analytics_engine_datasets",
                    json!({"binding": name, "dataset": dataset}),
                ),
                Binding::Assets {} => files = Some(name.clone()),
                Binding::Browser {} => {
                    optional.insert("browser".into(), json!({"binding": name}));
                }
                Binding::Images {} => {
                    optional.insert("images".into(), json!({"binding": name}));
                }
                Binding::WorkerLoader {} => {
                    listed(&mut optional, "worker_loaders", json!({"binding": name}))
                }
                Binding::VersionMetadata {} => {
                    optional.insert("version_metadata".into(), json!({"binding": name}));
                }
                Binding::Ai {} => stand_ins.ai = Some(name.clone()),
                Binding::Media {} => stand_ins.media = Some(name.clone()),
                Binding::VpcService { .. } => stand_ins.private.push(name.clone()),
                Binding::AiSearch { .. } => stand_ins.searches.push(name.clone()),
                Binding::Vectorize { .. } => stand_ins.indexes.push(name.clone()),
                Binding::SecretsStoreSecret {
                    store_id,
                    secret_name,
                } => {
                    if kept_secret(&root(), store_id, secret_name)?.is_none() {
                        return Err(Error::invalid(format!(
                            "local development cannot read the Secrets Store secret {name}, which the program looks up; give the Worker a plain variable in its local stage instead, or keep the secret as a ManagedSecret"
                        )));
                    }
                    listed(
                        &mut optional,
                        "secrets_store_secrets",
                        json!({"binding": name, "store_id": store_id, "secret_name": secret_name}),
                    );
                }
                Binding::Flagship { app_id } => listed(
                    &mut optional,
                    "flagship",
                    json!({"binding": name, "app_id": app_id}),
                ),
                Binding::Hyperdrive { id } => {
                    if read_if_present(&connection_in(&root(), id)?)?.is_none() {
                        return Err(Error::invalid(format!(
                            "local development has no database for the Hyperdrive binding {name}; declare its configuration in this stack"
                        )));
                    }
                    listed(
                        &mut optional,
                        "hyperdrive",
                        json!({"binding": name, "id": id}),
                    );
                }
            }
        }
        let consumers: Vec<Value> = deliveries
            .iter()
            .filter_map(|delivery| match delivery {
                Delivery::QueueConsumer { queue_name, .. } => Some(queue_name),
                Delivery::TailConsumer { .. } => None,
            })
            .map(|queue_name| {
                Ok(read_delivery(queue_name)?
                    .unwrap_or_else(|| json!({"queue": queue_name, "max_batch_timeout": 1})))
            })
            .collect::<Result<_>>()?;
        let module = std::path::absolute(props.module.path.join("index.js"))?;
        let imported = module.to_string_lossy().replace('\\', "/");
        let main = if stand_ins.is_empty() && !crate::durable::exports_classes(props) {
            Main::SelfContained(module)
        } else if stand_ins.is_empty() {
            Main::ImportsModule {
                path: config.with_file_name("entry.js"),
                source: crate::durable::main_module(&imported, props),
            }
        } else {
            let path = fixtures_path()?;
            let fixtures = path
                .as_deref()
                .map(Fixtures::read)
                .transpose()?
                .unwrap_or_default();
            let source = format!(
                "const bindings = {};\nconst fixtures = JSON.parse({});\nconst fixtureFile = {};\n{}",
                serde_json::to_string(&stand_ins)?,
                serde_json::to_string(&serde_json::to_string(&fixtures)?)?,
                serde_json::to_string(
                    &path
                        .as_deref()
                        .and_then(Path::file_name)
                        .unwrap_or("ai.fixtures.json".as_ref())
                        .to_string_lossy()
                )?,
                include_str!("local/ai.mjs").replace("./handler.js", &imported)
            ) + stand_ins
                .media
                .as_ref()
                .map_or("", |_| include_str!("local/media.mjs"))
                + match stand_ins.private.is_empty() {
                    true => "",
                    false => include_str!("local/private.mjs"),
                }
                + &crate::durable::class_exports(&serde_json::to_string(&imported)?, props);
            Main::ImportsModule {
                path: config.with_file_name("entry.js"),
                source,
            }
        };
        let mut document = json!({
            "name": worker,
            "compatibility_date": props.compatibility_date,
            "vars": vars,
            "kv_namespaces": kv,
            "d1_databases": d1,
            "r2_buckets": r2,
            "queues": {"producers": producers, "consumers": consumers},
            "services": services,
        });
        if !props.compatibility_flags.is_empty() {
            document["compatibility_flags"] = json!(props.compatibility_flags);
        }
        let tails = tail_consumers(&deliveries);
        if !tails.is_empty() {
            let tails = tails.iter().map(|service| json!({"service": service}));
            document["tail_consumers"] = tails.collect();
        }
        if !objects.is_empty() {
            document["durable_objects"] = json!({"bindings": objects});
        }
        if !flows.is_empty() {
            document["workflows"] = json!(flows);
        }
        if let Some(assets) = &props.assets {
            let mut entry = json!(props.asset_handling.clone().unwrap_or_default());
            entry["directory"] = json!(assets.path);
            if let Some(name) = files {
                entry["binding"] = json!(name);
            }
            optional.insert("assets".into(), entry);
        }
        if let Some(document) = document.as_object_mut() {
            document.extend(optional);
        }
        if let Some(exports) = crate::durable::exports(props, None) {
            document["exports"] = exports;
        }
        if !props.containers.is_empty() {
            let containers = props.containers.iter().map(|class| {
                let image = container_path(&worker, class)
                    .and_then(|path| read_if_present(&path))?
                    .unwrap_or_default();
                let image = String::from_utf8_lossy(&image);
                Ok(json!({"class_name": class, "image": image}))
            });
            document["containers"] = json!(containers.collect::<Result<Vec<_>>>()?);
        }
        for workflow in &props.workflows {
            let named = crate::workflows::named(&worker, workflow);
            document["exports"][workflow] = json!({"type": "workflow", "name": named});
        }
        main.configure(&mut document);
        if !props.crons.is_empty() {
            document["triggers"] = json!({"crons": props.crons});
        }
        if let Some(ms) = props.cpu_ms {
            document["limits"]["cpu_ms"] = json!(ms);
        }
        if let Some(count) = props.subrequests {
            document["limits"]["subrequests"] = json!(count);
        }
        let bytes = serde_json::to_vec_pretty(&document)?;
        Ok(LocalWorker {
            name: worker,
            config,
            bytes,
            main,
            secrets,
        })
    }

    pub(crate) fn fixtures(&self) -> Result<Option<String>> {
        self.main.source().map(|_| fixtures_digest()).transpose()
    }

    pub(crate) fn digest(&self) -> String {
        digest(
            &self.bytes,
            self.main.source(),
            self.secrets.as_ref().map(DevVars::bytes).as_deref(),
        )
    }

    pub(crate) fn write(&self) -> Result<()> {
        if let Main::ImportsModule { path, source } = &self.main {
            write_atomic(path, source.as_bytes())?;
        }
        remove(&dev_vars_temp(&self.config))?;
        match &self.secrets {
            Some(secrets) => write_private(&dev_vars(&self.config), &secrets.bytes())?,
            None => remove(&dev_vars(&self.config))?,
        }
        write_atomic(&self.config, &self.bytes)?;
        connect_workers(&root())
    }

    pub(crate) fn on_disk(name: &str) -> Result<Option<OnDisk>> {
        let config = worker_config(&std::path::absolute(root())?, name);
        let Some(bytes) = read_if_present(&config)? else {
            return Ok(None);
        };
        let document = serde_json::from_slice::<Value>(&bytes).ok();
        let imports = document.as_ref().is_some_and(imports_module);
        let entry = if imports {
            read_if_present(&config.with_file_name("entry.js"))?
        } else {
            None
        };
        let secrets = read_if_present(&dev_vars(&config))?;
        Ok(Some(OnDisk {
            name: document.and_then(|config| config["name"].as_str().map(str::to_owned)),
            digest: digest(&bytes, entry.as_deref(), secrets.as_deref()),
            fixtures: imports.then(fixtures_digest).transpose()?,
        }))
    }

    pub(crate) fn delete(name: &str) -> Result<()> {
        let config = worker_config(&std::path::absolute(root())?, name);
        remove(&config.with_file_name("entry.js"))?;
        remove(&dev_vars_temp(&config))?;
        remove(&dev_vars(&config))?;
        let env = config.with_file_name(".env");
        if read_if_present(&env)?.is_some_and(|held| spelters_env(&held)) {
            remove(&env)?;
        }
        remove(&config)?;
        connect_workers(&root())
    }
}

fn fixtures_digest() -> Result<String> {
    let bytes = match fixtures_path()? {
        Some(path) => read_if_present(&path)?,
        None => None,
    };
    Ok(Artifact::content_digest(bytes.unwrap_or_default()))
}

fn delivery_path(queue: &str) -> Result<PathBuf> {
    Ok(std::path::absolute(root())?
        .join("local")
        .join("deliveries")
        .join(format!("{queue}.json")))
}

fn read_delivery(queue: &str) -> Result<Option<Value>> {
    read_if_present(&delivery_path(queue)?)?
        .map(|bytes| Ok(serde_json::from_slice(&bytes)?))
        .transpose()
}

pub(crate) fn forget_delivery(queue: &str) -> Result<()> {
    remove(&delivery_path(queue)?)
}

pub(crate) fn deliver(props: &crate::queues::ConsumerProps) -> Result<()> {
    let config = worker_config(&std::path::absolute(root())?, &props.script);
    let Some(bytes) = read_if_present(&config)? else {
        return Err(Error::not_found(format!(
            "the Worker {} that consumes {} has no local configuration. Plan again",
            props.script, props.queue
        )));
    };
    let mut document: Value = serde_json::from_slice(&bytes)?;
    let mut consumer = json!({
        "queue": props.queue,
        "max_batch_timeout": props.batch_window.unwrap_or(1),
    });
    for (key, value) in [
        ("max_batch_size", props.batch_size),
        ("max_retries", props.max_retries),
        ("retry_delay", props.retry_delay),
        ("max_concurrency", props.max_concurrency),
    ] {
        if let Some(value) = value {
            consumer[key] = json!(value);
        }
    }
    if let Some(queue) = &props.dead_letter_queue {
        consumer["dead_letter_queue"] = json!(queue);
    }
    write_atomic(
        &delivery_path(&props.queue)?,
        &serde_json::to_vec_pretty(&consumer)?,
    )?;
    let Some(entry) = document["queues"]["consumers"]
        .as_array_mut()
        .and_then(|all| all.iter_mut().find(|c| c["queue"] == props.queue.as_str()))
    else {
        return Err(Error::invalid(format!(
            "the Worker {} has no handler for the queue {}. Plan again",
            props.script, props.queue
        )));
    };
    if *entry == consumer {
        return Ok(());
    }
    *entry = consumer;
    write_atomic(&config, &serde_json::to_vec_pretty(&document)?)
}

fn migrations_path(root: &Path, database: &str) -> Result<PathBuf> {
    Ok(std::path::absolute(root)?
        .join("local")
        .join("d1-migrations")
        .join(format!("{database}.json")))
}

pub(crate) fn keep_migrations(database: &str, files: Option<&Migrations>) -> Result<()> {
    let path = migrations_path(&root(), database)?;
    match files {
        Some(files) => write_atomic(&path, &serde_json::to_vec_pretty(files)?),
        None => remove(&path),
    }
}

pub(crate) fn kept_migrations(root: &Path, database: &str) -> Result<Option<Migrations>> {
    read_if_present(&migrations_path(root, database)?)?
        .map(|bytes| Ok(serde_json::from_slice(&bytes)?))
        .transpose()
}

/// Holds what the class's containers run: the path of a Dockerfile, or an
/// image in a registry.
fn container_path(script: &str, class: &str) -> Result<PathBuf> {
    Ok(std::path::absolute(root())?
        .join("local")
        .join("container-images")
        .join(format!("{script}.{class}")))
}

pub(crate) fn forget_container(script: &str, class: &str) -> Result<()> {
    remove(&container_path(script, class)?)
}

const SEEN: &str = "seen-";

/// Copies what a build sees of the directory to a new place, since Wrangler
/// builds again only when the path of the Dockerfile changes.
fn seen_by_build(directory: &str, before: &str) -> Result<String> {
    let containers = std::path::absolute(root())?.join("containers");
    fs::create_dir_all(&containers)?;
    let into = tempfile::Builder::new()
        .prefix(SEEN)
        .tempdir_in(&containers)?;
    let from = crate::container::directory(directory)?;
    let context = spelter_image::Context::read(&from, &root())?;
    context.copy(into.path())?;
    if let Some(old) = Path::new(before).parent()
        && old.parent() == Some(&containers)
        && (old.file_name()).is_some_and(|name| name.to_string_lossy().starts_with(SEEN))
        && old.is_dir()
    {
        fs::remove_dir_all(old)?;
    }
    let dockerfile = into.keep().join("Dockerfile");
    Ok(dockerfile.to_string_lossy().into_owned())
}

/// `edited` when the files of a Dockerfile's directory changed.
pub(crate) fn contain(props: &crate::container::ApplicationProps, edited: bool) -> Result<()> {
    let (script, class) = (&props.script, &props.class);
    let config = worker_config(&std::path::absolute(root())?, script);
    let mut document: Value = match read_if_present(&config)? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => Value::Null,
    };
    let entry = (document["containers"].as_array_mut())
        .and_then(|all| all.iter_mut().find(|c| c["class_name"] == class.as_str()));
    let Some(entry) = entry else {
        return Err(Error::invalid(format!(
            "the Worker {script} hosts no class {class} with a container in local development. Plan again"
        )));
    };
    let kept = container_path(script, class)?;
    let image = match &props.image {
        ImageSource::Executable { executable, .. } => {
            let dockerfile = executable.path.with_file_name("Dockerfile");
            dockerfile.to_string_lossy().into_owned()
        }
        ImageSource::Reference(image) => image.clone(),
        ImageSource::Directory { path } => {
            let before = read_if_present(&kept)?.unwrap_or_default();
            let before = String::from_utf8_lossy(&before).into_owned();
            match !edited && Path::new(&before).is_file() {
                true => before,
                false => seen_by_build(path, &before)?,
            }
        }
    };
    entry["image"] = json!(image);
    write_atomic(&kept, image.as_bytes())?;
    write_atomic(&config, &serde_json::to_vec_pretty(&document)?)
}

/// The configuration but for what the Worker's consumers and container
/// applications write into it.
fn without_delivery(mut config: Value) -> Value {
    if let Some(containers) = config["containers"].as_array_mut() {
        for container in containers {
            *container = json!({"class_name": container["class_name"].clone()});
        }
    }
    if let Some(consumers) = config["queues"]["consumers"].as_array_mut() {
        for consumer in consumers {
            *consumer = json!({"queue": consumer["queue"].clone()});
        }
    }
    config
}

fn as_spelter_writes_it(config: &[u8]) -> Option<Value> {
    let document: Value = serde_json::from_slice(config).ok()?;
    (serde_json::to_vec_pretty(&document).ok()? == config).then_some(document)
}

fn digest(config: &[u8], entry: Option<&[u8]>, secrets: Option<&[u8]>) -> String {
    let mut all = match as_spelter_writes_it(config) {
        Some(document) => serde_json::to_vec(&without_delivery(document)).unwrap_or_default(),
        None => config.to_vec(),
    };
    if let Some(entry) = entry {
        all.push(0);
        all.extend_from_slice(entry);
    }
    if let Some(secrets) = secrets {
        all.push(1);
        all.extend_from_slice(Artifact::content_digest(secrets).as_bytes());
    }
    Artifact::content_digest(all)
}

#[cfg(test)]
mod tests {
    use spelter::{Action, Artifact, LocalState, Stack};

    use crate::queues::{self, Batch};
    use crate::worker::Worker;

    spelter::declare! {
        Jobs: queues::Queue<String> = queues::Queue::new("Jobs");
    }

    async fn jobs(_: &(), _: Batch<Jobs>) -> spelter::Result<()> {
        Ok(())
    }

    #[tokio::test]
    async fn a_local_consumer_writes_how_its_queue_is_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("module");
        std::fs::create_dir(&module).unwrap();
        std::fs::write(module.join("index.js"), "export default {}").unwrap();
        std::fs::write(module.join("index_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let module = Artifact::from_path(&module).unwrap();
        let store = LocalState::new(dir.path().join("state"));
        let deploy = |retries: u32| {
            let app = Stack::new("inbox").program(move |cx| async move {
                cx.add(Worker::new("Api").handler(jobs).max_retries(retries));
                Ok(())
            });
            let (root, module, store) = (dir.path().to_path_buf(), module.clone(), store.clone());
            async move {
                super::ROOT
                    .scope(
                        root,
                        crate::build::PREBUILT.scope(
                            module,
                            app.deploy_dev("dev", crate::Cloudflare::local(), &store),
                        ),
                    )
                    .await
                    .unwrap()
            }
        };
        let config = |deployment: &spelter::Deployment| {
            let workers = deployment.resources_of::<Worker<()>>().unwrap();
            std::path::PathBuf::from(workers["Api"].config.clone().unwrap())
        };
        let retries = |deployment: &spelter::Deployment| {
            let config: serde_json::Value =
                serde_json::from_slice(&std::fs::read(config(deployment)).unwrap()).unwrap();
            config["queues"]["consumers"][0]["max_retries"].clone()
        };
        let first = deploy(3).await;
        assert_eq!(retries(&first), 3);

        let changed = deploy(5).await;
        let action = |id: &str| {
            changed
                .changes
                .iter()
                .find(|(changed, _)| changed == id)
                .map(|(_, action)| *action)
        };
        assert_eq!(action("Api"), Some(Action::Noop), "{:?}", changed.changes);
        assert_eq!(action("ApiJobsConsumer"), Some(Action::Update));
        assert_eq!(retries(&changed), 5);

        std::fs::remove_file(config(&changed)).unwrap();
        let repaired = deploy(5).await;
        assert_eq!(retries(&repaired), 5);
    }

    mod objects {
        use crate::durable::{Object, Objects, On, State};
        use crate::worker::{Request, Response, Worker};

        pub struct Room;

        impl Object for Room {
            const CLASS: &'static str = "Room";
            type Given = ChatDeps;
            async fn start(_: State, _: &ChatDeps) -> spelter::Result<Self> {
                Ok(Room)
            }
            async fn fetch(&self, _: &ChatDeps, _: Request) -> spelter::Result<Response> {
                Ok(Response::ok(""))
            }
        }

        #[allow(dead_code)]
        #[derive(spelter::Bindings)]
        pub struct ChatDeps {
            rooms: Objects<Room>,
        }

        #[allow(dead_code)]
        #[derive(spelter::Bindings)]
        pub struct FrontDeps {
            rooms: Objects<Room, On<Chat>>,
        }

        pub async fn chat(_: &ChatDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }

        pub async fn front(_: &FrontDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }

        #[allow(dead_code)]
        #[derive(spelter::Bindings)]
        pub struct AskDeps {
            ai: crate::ai::Run,
        }

        pub async fn ask(_: &AskDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }

        spelter::declare! {
            pub Chat: Worker<ChatDeps> = Worker::new("Chat").handler(chat).hosts::<Room>();
        }
    }

    mod calls {
        use crate::worker::{Calls, Entrypoint, On, Request, Response, Worker, entrypoint};

        pub struct Accounts;

        #[entrypoint]
        impl Entrypoint for Accounts {
            const NAME: &'static str = "Accounts";
            type Given = ();

            #[call]
            async fn balance(_: &(), account: String) -> spelter::Result<u64> {
                Ok(account.len() as u64)
            }
        }

        #[allow(dead_code)]
        #[derive(spelter::Bindings)]
        pub struct FrontDeps {
            accounts: Calls<Accounts, On<Api>>,
        }

        pub async fn front(_: &FrontDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }

        spelter::declare! {
            pub Api: Worker<()> = Worker::new("Api").answers::<Accounts>();
        }
    }

    #[tokio::test]
    async fn a_local_worker_exports_the_entrypoints_it_answers_and_binds_another_workers() {
        use spelter::Bindings;
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("module");
        std::fs::create_dir(&module).unwrap();
        std::fs::write(module.join("index.js"), "export default {}").unwrap();
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        let contract = &<calls::FrontDeps as Bindings<Worker>>::CONTRACT;
        wasm.extend_from_slice(&crate::build::evidence(contract)[8..]);
        std::fs::write(module.join("index_bg.wasm"), wasm).unwrap();
        let imported = std::path::absolute(module.join("index.js")).unwrap();
        let module = Artifact::from_path(&module).unwrap();
        let digest = module.digest.clone();
        let store = LocalState::new(dir.path().join("state"));
        let app = Stack::new("bank").program(move |cx| async move {
            let front = Worker::new("Front").handler(calls::front);
            cx.add(front.compatibility_flags(["nodejs_compat"]));
            Ok(())
        });
        let deployment = super::ROOT
            .scope(
                dir.path().to_path_buf(),
                crate::build::PREBUILT.scope(
                    module,
                    app.deploy_dev("dev", crate::Cloudflare::local(), &store),
                ),
            )
            .await
            .unwrap();
        let workers = deployment.resources_of::<Worker<()>>().unwrap();
        let config = |id: &str| -> serde_json::Value {
            let path = workers[id].config.clone().unwrap();
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        let front = config("Front");
        assert_eq!(
            front["services"],
            serde_json::json!([{"binding": "API_ACCOUNTS", "service": workers["Api"].name, "entrypoint": "Accounts"}])
        );
        assert_eq!(front["vars"]["SPELTER_BUILD"], serde_json::json!(digest));
        assert_eq!(
            front["compatibility_flags"],
            serde_json::json!(["nodejs_compat"])
        );
        let api = config("Api");
        assert!(api.get("compatibility_flags").is_none(), "{api}");
        assert_eq!(api["vars"]["SPELTER_BUILD"], serde_json::json!(digest));
        assert!(api.get("exports").is_none(), "{api}");
        let main = std::fs::read_to_string(api["main"].as_str().unwrap()).unwrap();
        let imported =
            serde_json::to_string(&imported.to_string_lossy().replace('\\', "/")).unwrap();
        assert_eq!(
            main,
            format!(
                "export * from {imported};\nexport {{ default }} from {imported};\nimport {{ entrypoint }} from {imported};\nexport const Accounts = entrypoint(\"Accounts\");\n"
            )
        );
    }

    mod flows {
        use crate::worker::{Request, Response, Worker};
        use crate::workflows::{Event, On, Step, Workflow, Workflows};

        pub struct Checkout;

        impl Workflow for Checkout {
            const NAME: &'static str = "Checkout";
            type Given = ShopDeps;
            type Params = ();
            type Output = ();
            async fn run(_: &ShopDeps, _: Event<()>, _: &Step<Self>) -> spelter::Result<()> {
                Ok(())
            }
        }

        pub struct Refund;

        impl Workflow for Refund {
            const NAME: &'static str = "Refund";
            type Given = ();
            type Params = ();
            type Output = ();
            async fn run(_: &(), _: Event<()>, _: &Step<Self>) -> spelter::Result<()> {
                Ok(())
            }
        }

        #[allow(dead_code)]
        #[derive(spelter::Bindings)]
        pub struct ShopDeps {
            checkouts: Workflows<Checkout>,
        }

        #[allow(dead_code)]
        #[derive(spelter::Bindings)]
        pub struct FrontDeps {
            checkouts: Workflows<Checkout, On<Shop>>,
        }

        pub async fn shop(_: &ShopDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }

        pub async fn front(_: &FrontDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }

        spelter::declare! {
            pub Shop: Worker<ShopDeps> = Worker::new("Shop").handler(shop).runs::<Checkout>();
        }
    }

    #[tokio::test]
    async fn a_local_worker_runs_its_workflows_and_binds_another_workers() {
        use spelter::Bindings;
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("module");
        std::fs::create_dir(&module).unwrap();
        std::fs::write(module.join("index.js"), "export default {}").unwrap();
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        for contract in [
            &<flows::ShopDeps as Bindings<Worker>>::CONTRACT,
            &<flows::FrontDeps as Bindings<Worker>>::CONTRACT,
        ] {
            wasm.extend_from_slice(&crate::build::evidence(contract)[8..]);
        }
        std::fs::write(module.join("index_bg.wasm"), wasm).unwrap();
        let imported = std::path::absolute(module.join("index.js")).unwrap();
        let module = Artifact::from_path(&module).unwrap();
        let store = LocalState::new(dir.path().join("state"));
        let app = Stack::new("shop").program(move |cx| async move {
            cx.add(Worker::new("Front").handler(flows::front));
            let back = Worker::new("Back").handler(plain);
            cx.add(back.runs::<flows::Refund>());
            Ok(())
        });
        let deployment = super::ROOT
            .scope(
                dir.path().to_path_buf(),
                crate::build::PREBUILT.scope(
                    module,
                    app.deploy_dev("dev", crate::Cloudflare::local(), &store),
                ),
            )
            .await
            .unwrap();
        let workers = deployment.resources_of::<Worker<()>>().unwrap();
        let config = |id: &str| -> serde_json::Value {
            let path = workers[id].config.clone().unwrap();
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        let host = &workers["Shop"].name;
        let named = format!("{host}-checkout");
        let shop = config("Shop");
        assert_eq!(
            shop["workflows"],
            serde_json::json!([{"name": named, "binding": "CHECKOUT", "class_name": "Checkout"}])
        );
        assert_eq!(
            shop["exports"],
            serde_json::json!({"Checkout": {"type": "workflow", "name": named}})
        );
        assert!(shop.get("durable_objects").is_none());
        let main = std::fs::read_to_string(shop["main"].as_str().unwrap()).unwrap();
        let imported =
            serde_json::to_string(&imported.to_string_lossy().replace('\\', "/")).unwrap();
        assert_eq!(
            main,
            format!(
                "export * from {imported};\nexport {{ default }} from {imported};\nimport {{ WorkflowEntrypoint }} from \"cloudflare:workers\";\nimport {{ NonRetryableError }} from \"cloudflare:workflows\";\nimport {{ workflow }} from {imported};\nexport const Checkout = workflow(\"Checkout\", WorkflowEntrypoint, NonRetryableError);\n"
            )
        );
        let front = config("Front");
        assert_eq!(
            front["workflows"],
            serde_json::json!([{"name": named, "binding": "SHOP_CHECKOUT", "class_name": "Checkout", "script_name": host}])
        );
        assert!(front.get("exports").is_none() && front["no_bundle"] == true);
        let back = config("Back");
        let named = format!("{}-refund", workers["Back"].name);
        assert_eq!(
            back["exports"],
            serde_json::json!({"Refund": {"type": "workflow", "name": named}})
        );
        assert!(back.get("workflows").is_none());
    }

    #[tokio::test]
    async fn a_local_worker_exports_its_classes_and_binds_another_workers() {
        use spelter::Bindings;
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("module");
        std::fs::create_dir(&module).unwrap();
        std::fs::write(module.join("index.js"), "export default {}").unwrap();
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        for contract in [
            &<objects::ChatDeps as Bindings<Worker>>::CONTRACT,
            &<objects::FrontDeps as Bindings<Worker>>::CONTRACT,
            &<objects::AskDeps as Bindings<Worker>>::CONTRACT,
        ] {
            wasm.extend_from_slice(&crate::build::evidence(contract)[8..]);
        }
        std::fs::write(module.join("index_bg.wasm"), wasm).unwrap();
        let imported = std::path::absolute(module.join("index.js")).unwrap();
        let module = Artifact::from_path(&module).unwrap();
        let digest = module.digest.clone();
        let store = LocalState::new(dir.path().join("state"));
        let app = Stack::new("inbox").program(move |cx| async move {
            cx.add(Worker::new("Front").handler(objects::front));
            cx.add(Worker::new("Ask").handler(objects::ask));
            Ok(())
        });
        let deployment = super::ROOT
            .scope(
                dir.path().to_path_buf(),
                crate::build::PREBUILT.scope(
                    module,
                    app.deploy_dev("dev", crate::Cloudflare::local(), &store),
                ),
            )
            .await
            .unwrap();
        let workers = deployment.resources_of::<Worker<()>>().unwrap();
        let config = |id: &str| -> serde_json::Value {
            let path = workers[id].config.clone().unwrap();
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        let chat = config("Chat");
        assert_eq!(chat["vars"]["SPELTER_BUILD"], serde_json::json!(digest));
        assert_eq!(
            config("Front")["vars"]["SPELTER_BUILD"],
            serde_json::json!(digest)
        );
        assert!(config("Ask")["vars"].get("SPELTER_BUILD").is_none());
        assert_eq!(
            chat["durable_objects"],
            serde_json::json!({"bindings": [{"name": "ROOM", "class_name": "Room"}]})
        );
        assert_eq!(
            chat["exports"],
            serde_json::json!({"Room": {"type": "durable-object", "storage": "sqlite"}})
        );
        let main = std::fs::read_to_string(chat["main"].as_str().unwrap()).unwrap();
        assert!(
            main.contains("export const Room = durable(\"Room\");"),
            "{main}"
        );
        let front = config("Front");
        assert_eq!(
            front["durable_objects"],
            serde_json::json!({"bindings": [
                {"name": "CHAT_ROOM", "class_name": "Room", "script_name": workers["Chat"].name}
            ]})
        );
        assert!(front.get("exports").is_none() && front["no_bundle"] == true);
        assert_eq!(front["main"], serde_json::json!(imported));
        let ask = config("Ask");
        assert!(ask.get("exports").is_none() && ask.get("durable_objects").is_none());
        let main = std::fs::read_to_string(ask["main"].as_str().unwrap()).unwrap();
        let imported = imported.to_string_lossy().replace('\\', "/");
        let stand_in = include_str!("local/ai.mjs").replace("./handler.js", &imported);
        assert!(main.ends_with(&stand_in), "{main}");
    }

    #[tokio::test]
    async fn a_worker_without_the_newer_bindings_writes_and_uploads_what_it_did() {
        use crate::binding::{Allow, Allowed, Binding, Delivery};
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("module");
        std::fs::create_dir(&module).unwrap();
        std::fs::write(module.join("index.js"), "export default {}").unwrap();
        std::fs::write(module.join("index_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let props = crate::worker::WorkerProps {
            module: Artifact::from_path(&module).unwrap(),
            compatibility_date: "2026-10-01".into(),
            events: vec!["fetch".into(), "queue".into(), "scheduled".into()],
            crons: vec!["0 * * * *".into()],
            public: true,
            logs: Some(true),
            cpu_ms: Some(50),
            subrequests: Some(20),
            classes: Vec::new(),
            renamed_classes: Default::default(),
            object_updates: None,
            containers: Vec::new(),
            online: Vec::new(),
            workflows: Vec::new(),
            compatibility_flags: Vec::new(),
            entrypoints: Vec::new(),
            assets: None,
            asset_handling: None,
            placement: None,
            schemas: Default::default(),
            jobs: Default::default(),
        };
        let binding = |name: &str, binding| {
            Allow::Binding(Allowed {
                name: name.into(),
                binding,
            })
        };
        let allow = vec![
            binding(
                "NOTES",
                Binding::KvNamespace {
                    namespace_id: "abc".into(),
                },
            ),
            binding("AI", Binding::Ai {}),
            binding("MODE", Binding::PlainText { text: "on".into() }),
            Allow::Delivery(Delivery::QueueConsumer {
                queue_name: "jobs".into(),
                handler: "JOBS".into(),
            }),
        ];
        let secrets =
            super::Secrets::from([("TOKEN".to_owned(), spelter::Secret::new("t".to_owned()))]);
        let identity = spelter::Identity {
            stack: "web",
            stage: "prod",
            id: "Api",
            instance: "i1",
            naming_id: None,
        };
        let mut props_json = serde_json::to_value(&props).unwrap();
        props_json["module"] = serde_json::json!(null);
        assert_eq!(
            props_json.to_string(),
            r#"{"classes":[],"compatibility_date":"2026-10-01","cpu_ms":50,"crons":["0 * * * *"],"events":["fetch","queue","scheduled"],"logs":true,"module":null,"public":true,"renamed_classes":{},"subrequests":20}"#
        );
        let metadata = crate::remote::worker::metadata(
            identity,
            (&props, None),
            allow.clone(),
            &secrets,
            None,
        )
        .unwrap();
        assert_eq!(
            metadata.to_string(),
            r#"{"bindings":[{"name":"AI","type":"ai"},{"name":"MODE","text":"on","type":"plain_text"},{"name":"NOTES","namespace_id":"abc","type":"kv_namespace"},{"name":"SPELTER_FUNCTION","text":"Api","type":"plain_text"},{"name":"SPELTER_QUEUES","text":"{\"jobs\":\"JOBS\"}","type":"plain_text"},{"name":"SPELTER_STAGE","text":"prod","type":"plain_text"},{"name":"TOKEN","type":"secret_text"}],"compatibility_date":"2026-10-01","limits":{"cpu_ms":50,"subrequests":20},"main_module":"index.js","observability":{"enabled":true,"logs":{"enabled":true,"invocation_logs":false,"persist":true}}}"#
        );
        assert_eq!(
            crate::remote::worker::digest(&metadata, &props),
            "eba5f01e078e74a6fcbdec871487c8d92f05a4970ef6f4c8427a33d2c7f041e4"
        );
        let local = super::ROOT.scope(dir.path().to_path_buf(), async {
            super::LocalWorker::new(identity, &props, allow, &secrets).unwrap()
        });
        let local = local.await;
        let mut document: serde_json::Value = serde_json::from_slice(&local.bytes).unwrap();
        document["main"] = serde_json::json!(null);
        assert_eq!(
            document.to_string(),
            r#"{"compatibility_date":"2026-10-01","d1_databases":[],"kv_namespaces":[{"binding":"NOTES","id":"abc"}],"limits":{"cpu_ms":50,"subrequests":20},"main":null,"name":"web-api-prod-","queues":{"consumers":[{"max_batch_timeout":1,"queue":"jobs"}],"producers":[]},"r2_buckets":[],"services":[],"triggers":{"crons":["0 * * * *"]},"vars":{"MODE":"on","SPELTER_FUNCTION":"Api","SPELTER_QUEUES":"{\"jobs\":\"JOBS\"}","SPELTER_STAGE":"prod"}}"#
        );
        let module = std::path::absolute(props.module.path.join("index.js")).unwrap();
        let module = module.to_string_lossy().replace('\\', "/");
        let entry = std::str::from_utf8(local.main.source().unwrap()).unwrap();
        assert_eq!(
            Artifact::content_digest(entry.replace(&module, "MODULE")),
            "d4b3eb2645c2d7207b51ff727e0d26b14190ad9fc50a13e7560a0f8380f99162"
        );
        let props = serde_json::to_value(&props).unwrap();
        let inspection = spelter::Inspection {
            props: &props,
            target: None,
            destination: None,
            private_wiring: false,
        };
        let cloud = crate::Cloudflare::local();
        let described =
            <crate::Cloudflare as spelter::Provider<crate::worker::Worker<()>>>::describe(
                &cloud,
                &inspection,
            );
        assert_eq!(
            serde_json::to_string(&described).unwrap(),
            r#"{"access":{"crons":["0 * * * *"],"events":["fetch","queue","scheduled"],"public":true},"artifacts":{"module":"b045c9c947c3cd0e33807766376f238490d8f6a5dfcbb3ddfb058f1c494b3230"}}"#
        );
    }

    #[test]
    fn secrets_are_quoted_as_wrangler_reads_them_back() {
        let secrets = |value: &str| {
            super::dev_vars_body(&super::Secrets::from([(
                "TOKEN".to_owned(),
                spelter::Secret::new(value.to_owned()),
            )]))
        };
        assert_eq!(secrets("plain").unwrap(), "TOKEN='plain'\n");
        assert_eq!(secrets("it's").unwrap(), "TOKEN=`it's`\n");
        assert_eq!(secrets("it's `x`").unwrap(), "TOKEN=\"it's `x`\"\n");
        assert!(secrets("it's `x` \\n").is_err());
        assert!(secrets("'`\"").is_err());
    }

    std::thread_local! {
        static TOKEN: std::cell::RefCell<String> = std::cell::RefCell::new("first-canary-4f1a".into());
    }

    struct Token;

    impl spelter::SecretSource for Token {
        const NAME: &'static str = "SPELTER_LOCAL_TOKEN";

        fn read() -> spelter::Result<spelter::Secret<String>> {
            Ok(spelter::Secret::new(
                TOKEN.with(|token| token.borrow().clone()),
            ))
        }
    }

    spelter::vars! {
        Limit: u32 = 3;
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct ApiDeps {
        token: spelter::SecretValue<Token>,
        limit: spelter::Var<Limit>,
    }

    async fn fetch(
        _deps: &ApiDeps,
        _: crate::worker::Request,
    ) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(""))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_local_worker_reads_its_secrets_from_a_file_only_its_owner_can_read() {
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("module");
        std::fs::create_dir(&module).unwrap();
        std::fs::write(module.join("index.js"), "export default {}").unwrap();
        std::fs::write(
            module.join("index_bg.wasm"),
            crate::build::evidence(&<ApiDeps as spelter::Bindings<Worker>>::CONTRACT),
        )
        .unwrap();
        let module = Artifact::from_path(&module).unwrap();
        let store = LocalState::new(dir.path().join("state"));
        let deploy = || {
            let app = Stack::new("inbox").program(|cx| async move {
                cx.add(Worker::new("Api").handler(fetch));
                Ok(())
            });
            let (root, module, store) = (dir.path().to_path_buf(), module.clone(), store.clone());
            async move {
                super::ROOT
                    .scope(
                        root,
                        crate::build::PREBUILT.scope(
                            module,
                            app.deploy_dev("dev", crate::Cloudflare::local(), &store),
                        ),
                    )
                    .await
                    .unwrap()
            }
        };
        let everything_on_disk = || {
            let mut all = Vec::new();
            for entry in walk(dir.path()) {
                if entry.file_name() != Some(std::ffi::OsStr::new(".dev.vars")) {
                    all.extend(std::fs::read(&entry).unwrap());
                }
            }
            String::from_utf8_lossy(&all).into_owned()
        };
        let first = deploy().await;
        let config = std::path::PathBuf::from(
            first.resources_of::<Worker<()>>().unwrap()["Api"]
                .config
                .clone()
                .unwrap(),
        );
        let secrets = config.with_file_name(".dev.vars");
        let file = std::fs::read_to_string(&secrets).unwrap();
        assert!(file.ends_with("\nTOKEN='first-canary-4f1a'\n"), "{file}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&secrets).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(document["vars"]["LIMIT"], "3");
        assert!(!everything_on_disk().contains("first-canary"));

        let again = deploy().await;
        let api = again.changes.iter().find(|(id, _)| id == "Api").unwrap().1;
        assert_eq!(api, Action::Noop, "{:?}", again.changes);
        assert_eq!(std::fs::read_to_string(&secrets).unwrap(), file);

        TOKEN.with(|token| *token.borrow_mut() = "second-canary-9b2c".into());
        let rotated = deploy().await;
        let api = rotated
            .changes
            .iter()
            .find(|(id, _)| id == "Api")
            .unwrap()
            .1;
        assert_eq!(api, Action::Update, "{:?}", rotated.changes);
        let file = std::fs::read_to_string(&secrets).unwrap();
        assert!(file.ends_with("\nTOKEN='second-canary-9b2c'\n"), "{file}");
        assert!(!everything_on_disk().contains("canary"));
    }

    fn module_for(
        dir: &std::path::Path,
        name: &str,
        contract: &spelter::BindingContract,
    ) -> Artifact {
        let module = dir.join(name);
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("index.js"), "export default {}").unwrap();
        std::fs::write(
            module.join("index_bg.wasm"),
            crate::build::evidence(contract),
        )
        .unwrap();
        Artifact::from_path(&module).unwrap()
    }

    async fn plain(_: &(), _: crate::worker::Request) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(""))
    }

    async fn deploy_local(
        dir: &std::path::Path,
        module: &Artifact,
        program: fn(spelter::Scope) -> spelter::Result<()>,
    ) -> spelter::Result<spelter::Deployment> {
        let store = LocalState::new(dir.join("state"));
        let app = Stack::new("inbox").program(move |cx| async move {
            program(cx)?;
            Ok(())
        });
        super::ROOT
            .scope(
                dir.to_path_buf(),
                crate::build::PREBUILT.scope(
                    module.clone(),
                    app.deploy_dev("dev", crate::Cloudflare::local(), &store),
                ),
            )
            .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_secrets_file_goes_with_the_secret_and_with_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let with = module_for(
            dir.path(),
            "with",
            &<ApiDeps as spelter::Bindings<Worker>>::CONTRACT,
        );
        let without = module_for(
            dir.path(),
            "without",
            &<() as spelter::Bindings<Worker>>::CONTRACT,
        );
        let secret = |cx: spelter::Scope| {
            cx.add(Worker::new("Api").handler(fetch));
            Ok(())
        };
        let first = deploy_local(dir.path(), &with, secret).await.unwrap();
        let config = std::path::PathBuf::from(
            first.resources_of::<Worker<()>>().unwrap()["Api"]
                .config
                .clone()
                .unwrap(),
        );
        let secrets = super::dev_vars(&config);
        assert!(secrets.is_file(), "no {}", secrets.display());
        let left = super::dev_vars_temp(&config);
        std::fs::write(&left, "TOKEN='left-canary'\n").unwrap();

        deploy_local(dir.path(), &without, |cx| {
            cx.add(Worker::new("Api").handler(plain));
            Ok(())
        })
        .await
        .unwrap();
        assert!(config.is_file());
        assert!(
            !secrets.exists(),
            "the Worker no longer has a secret, but its file is there"
        );
        assert!(!left.exists(), "a crashed write's file is still there");

        deploy_local(dir.path(), &with, secret).await.unwrap();
        assert!(secrets.is_file());
        std::fs::write(&left, "TOKEN='left-canary'\n").unwrap();
        deploy_local(dir.path(), &with, |_| Ok(())).await.unwrap();
        assert!(!config.exists());
        assert!(
            !secrets.exists(),
            "the Worker is deleted, but its secrets are there"
        );
        assert!(
            !left.exists(),
            "the Worker is deleted, but a crashed write's file is there"
        );
    }

    #[test]
    fn the_secrets_file_has_a_random_second_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".dev.vars");
        let secrets =
            super::Secrets::from([("TOKEN".to_owned(), spelter::Secret::new("value".to_owned()))]);
        let file = || super::DevVars::new(&path, &secrets).unwrap().unwrap();
        let first = String::from_utf8(file().bytes()).unwrap();
        let second = String::from_utf8(file().bytes()).unwrap();
        let salt = |file: &str| file.lines().nth(1).unwrap().to_owned();
        assert_ne!(salt(&first), salt(&second), "the second line is not random");
        let random = salt(&first);
        assert!(
            random.len() == 34
                && random.starts_with("# ")
                && random[2..].bytes().all(|b| b.is_ascii_hexdigit()),
            "{random}"
        );
        std::fs::write(&path, &first).unwrap();
        let kept = file().bytes();
        assert_eq!(kept, first.as_bytes(), "the same secrets rewrote the file");
    }

    #[test]
    fn a_secret_with_a_carriage_return_is_refused_for_local_development() {
        for value in ["a\rb", "a\r\nb", "a\r"] {
            let error = super::dev_vars_body(&super::Secrets::from([(
                "TOKEN".to_owned(),
                spelter::Secret::new(value.to_owned()),
            )]))
            .unwrap_err()
            .to_string();
            assert!(error.contains("carriage return"), "{error}");
            assert!(!error.contains(value), "{error}");
        }
    }

    struct SpelterFunction;
    impl spelter::SecretSource for SpelterFunction {
        const NAME: &'static str = "SPELTER_LOCAL_CLASH";
        fn read() -> spelter::Result<spelter::Secret<String>> {
            Ok(spelter::Secret::new("clash-canary".to_owned()))
        }
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct SpelterNamed {
        token: spelter::SecretValue<SpelterFunction>,
    }

    async fn spelter_named(
        _: &SpelterNamed,
        _: crate::worker::Request,
    ) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(""))
    }

    mod clash {
        spelter::vars! { pub Token: u32 = 3; }
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct SecretAndVariable {
        token: spelter::SecretValue<Token>,
        limit: spelter::Var<clash::Token>,
    }

    async fn secret_and_variable(
        _: &SecretAndVariable,
        _: crate::worker::Request,
    ) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(""))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_name_clash_is_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let module = module_for(
            dir.path(),
            "named",
            &<SpelterNamed as spelter::Bindings<Worker>>::CONTRACT,
        );
        let error = deploy_local(dir.path(), &module, |cx| {
            cx.add(crate::kv::Namespace::new("Notes"));
            cx.add(Worker::new("Api").handler(spelter_named));
            Ok(())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("the secret SPELTER_FUNCTION has a name that starts with SPELTER_")
                && error.contains("the Worker's own variable has that name"),
            "{error}"
        );
        assert!(
            !dir.path().join("workers").exists(),
            "a refused Worker was written"
        );
        assert!(
            !dir.path().join("local").exists(),
            "a refused program wrote a resource"
        );

        let module = module_for(
            dir.path(),
            "both",
            &<SecretAndVariable as spelter::Bindings<Worker>>::CONTRACT,
        );
        let error = deploy_local(dir.path(), &module, |cx| {
            cx.add(crate::kv::Namespace::new("Notes"));
            cx.add(Worker::new("Api").handler(secret_and_variable));
            Ok(())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("the secret TOKEN and a variable have the same name"),
            "{error}"
        );
        assert!(
            !dir.path().join("workers").exists(),
            "a refused Worker was written"
        );
        assert!(
            !dir.path().join("local").exists(),
            "a refused program wrote a resource"
        );
        assert!(!error.contains("canary"));
    }

    mod first_notes {
        spelter::declare! {
            pub Notes: crate::kv::Namespace = crate::kv::Namespace::new("Notes");
        }
    }

    mod second_notes {
        spelter::declare! {
            pub Notes: crate::kv::Namespace = crate::kv::Namespace::new("OtherNotes");
        }
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct TwoNamespaces {
        first: crate::kv::Store<first_notes::Notes>,
        second: crate::kv::Store<second_notes::Notes>,
    }

    async fn two_namespaces(
        _: &TwoNamespaces,
        _: crate::worker::Request,
    ) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(""))
    }

    struct Held<const N: u8>;

    impl<const N: u8> spelter::Bindings<Worker> for Held<N> {
        const CONTRACT: spelter::BindingContract = spelter::BindingContract::Label("secret");
        type Wiring = String;

        fn grant(_: &spelter::Scope) -> spelter::Result<spelter::Grant<Worker, String>> {
            Ok(spelter::Grant::new("Test.Held", "HELD".to_owned()).allow(
                crate::binding::Allow::binding(
                    "HELD",
                    crate::values::SECRET_TEXT,
                    [(
                        "text",
                        spelter::Input::from(spelter::Secret::new(format!("held-canary-{N}")))
                            .erase(),
                    )],
                ),
            ))
        }

        async fn connect(_: String, _: &crate::worker::Env) -> spelter::Result<Self> {
            Ok(Held)
        }
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct TwoHeld {
        first: Held<1>,
        second: Held<2>,
    }

    async fn two_held(
        _: &TwoHeld,
        _: crate::worker::Request,
    ) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(""))
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct SameHeld {
        first: Held<1>,
        second: Held<1>,
    }

    async fn same_held(
        _: &SameHeld,
        _: crate::worker::Request,
    ) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(""))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn equal_held_values_share_a_binding() {
        let dir = tempfile::tempdir().unwrap();
        let module = module_for(
            dir.path(),
            "same",
            &<SameHeld as spelter::Bindings<Worker>>::CONTRACT,
        );
        deploy_local(dir.path(), &module, |cx| {
            cx.add(Worker::new("Api").handler(same_held));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn two_things_declared_under_one_name_are_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let module = module_for(
            dir.path(),
            "namespaces",
            &<TwoNamespaces as spelter::Bindings<Worker>>::CONTRACT,
        );
        let error = deploy_local(dir.path(), &module, |cx| {
            cx.add(Worker::new("Api").handler(two_namespaces));
            Ok(())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("two capabilities need the binding NOTES for different things"),
            "{error}"
        );
        assert!(
            !dir.path().join("local").exists(),
            "a refused program wrote a resource"
        );

        let module = module_for(
            dir.path(),
            "held",
            &<TwoHeld as spelter::Bindings<Worker>>::CONTRACT,
        );
        let error = deploy_local(dir.path(), &module, |cx| {
            cx.add(crate::kv::Namespace::new("Notes"));
            cx.add(Worker::new("Api").handler(two_held));
            Ok(())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("two different secrets are given under the name HELD"),
            "{error}"
        );
        assert!(
            !dir.path().join("local").exists(),
            "a refused program wrote a resource"
        );
        assert!(!error.contains("canary"));
    }

    #[test]
    fn local_secrets_need_names_wrangler_reads() {
        for name in ["$KV", "東京", "A$"] {
            let error = crate::binding::check_names([(
                name.to_owned(),
                serde_json::json!({"type":"secret_text"}),
            )])
            .unwrap_err()
            .to_string();
            assert!(
                error.contains(name) && error.contains(".dev.vars"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_binding_name_that_starts_with_a_digit_is_refused() {
        for name in ["1ST", "", "A-B", "🪵", "a b", "\u{301}A"] {
            let error = crate::binding::check_names([(
                name.to_owned(),
                serde_json::json!({"type": "plain_text", "text": "x"}),
            )])
            .unwrap_err()
            .to_string();
            assert!(error.contains("invalid Worker binding name"), "{error}");
        }
        for name in ["$KV", "A$", "東京", "Å1", "a\u{301}", "a\u{200c}", "℘"] {
            crate::binding::check_names([(
                name.to_owned(),
                serde_json::json!({"type":"plain_text","text":"x"}),
            )])
            .unwrap();
        }
        crate::binding::check_names([
            (
                "_PRIVATE".to_owned(),
                serde_json::json!({"type": "plain_text", "text": "x"}),
            ),
            (
                "A1".to_owned(),
                serde_json::json!({"type": "plain_text", "text": "x"}),
            ),
        ])
        .unwrap();
    }

    fn walk(path: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(walk(&path));
            } else {
                files.push(path);
            }
        }
        files
    }
}
