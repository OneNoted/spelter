//! Local development: every declared resource stands in for itself in
//! local Wrangler, and every Worker gets a Wrangler configuration.
//!
//! Nothing here reaches Cloudflare. A KV namespace, a D1 database, an R2
//! bucket or a queue is a name and an identifier that Wrangler's local
//! runtime keeps its data under; Workers AI, AI Search and Vectorize
//! answer from recorded calls. What the provider writes lives under the
//! stack's `.spelter` directory, and each record names its stack, so a
//! file someone else put there is never taken for ours.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use spelter::{Artifact, Error, Found, Identity, NameOptions, Result};

use crate::ai::Fixtures;
use crate::binding::{Allow, Allowed, Binding, Delivery, QUEUES_VAR, Secrets, queue_handlers};
use crate::worker::WorkerProps;

tokio::task_local! {
    /// Where a standalone build keeps the local stand-ins it deploys to,
    /// apart from a development session's.
    pub(crate) static ROOT: PathBuf;
}

/// Where local development keeps what the provider writes.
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

/// Where a Worker's `.dev.vars` is written before it is renamed into
/// place. A crash between the two leaves it, holding the secrets, so every
/// write and every delete removes it.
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

/// The lines of a `.dev.vars` file that hold these secrets, quoted so that
/// the dotenv parser Wrangler uses reads each back as it is: single quotes
/// keep everything, backticks too, and double quotes everything but `\n`
/// and `\r`, which they turn into line breaks.
fn dev_vars_body(secrets: &Secrets) -> Result<String> {
    let mut body = String::new();
    for (name, secret) in secrets {
        let value = secret.expose();
        // The parser turns every `\r\n` and `\r` in the file into `\n`
        // before it reads a line, quoted or not, so no quoting keeps one.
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

/// What a Worker's `.dev.vars` should hold: what is on disk when it holds
/// these secrets already, so that its digest stays the same, or else the
/// header, a new random line, and the secrets. The random line, the
/// second, makes the digest of the file, which state keeps, useless for
/// guessing a secret without the file itself.
fn dev_vars_file(path: &Path, secrets: &Secrets) -> Result<Option<Vec<u8>>> {
    if secrets.is_empty() {
        return Ok(None);
    }
    let body = dev_vars_body(secrets)?;
    if let Ok(existing) = fs::read(path)
        && let Ok(text) = std::str::from_utf8(&existing)
        && text
            .strip_prefix(DEV_VARS_HEADER)
            .and_then(|rest| rest.split_once('\n'))
            .is_some_and(|(salt, rest)| salt.starts_with("# ") && rest == body)
    {
        return Ok(Some(existing));
    }
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|error| Error::msg(error.to_string()))?;
    let salt: String = salt.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(Some(
        format!("{DEV_VARS_HEADER}# {salt}\n{body}").into_bytes(),
    ))
}

/// Write a file only its owner can read.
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

/// A physical name for local Wrangler, the same shape Cloudflare takes.
pub(crate) fn name(identity: Identity<'_>) -> String {
    identity.physical_name_with(&NameOptions::default().lowercase().max_length(60))
}

/// A stable identifier from a name: what Wrangler's local runtime keys a
/// namespace or database on. The same declaration keeps its data across
/// restarts, and two stages never share it.
pub(crate) fn id(name: &str) -> String {
    Artifact::content_digest(name)[..32].to_owned()
}

/// What a local resource leaves behind, so that observing it means
/// something: it exists after apply and not after delete.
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
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let record: Record<A> = serde_json::from_slice(&bytes)
        .map_err(|_| Error::invalid(format!("{} is not a local record", path.display())))?;
    Ok(Some(if record.owner == owner(identity) {
        Found::ours(record.attrs)
    } else {
        Found::foreign(record.attrs)
    }))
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

/// What a Worker's local configuration is made of.
pub(crate) struct LocalWorker {
    pub(crate) name: String,
    pub(crate) config: PathBuf,
    pub(crate) bytes: Vec<u8>,
    entry: Option<(PathBuf, String)>,
    /// The `.dev.vars` file that holds its secrets, if it is given any.
    secrets: Option<Vec<u8>>,
}

/// Where the local AI fixtures are: `SPELTER_AI_FIXTURES`, or
/// `ai.fixtures.json` beside the package.
pub(crate) fn fixtures_path() -> Result<Option<PathBuf>> {
    if let Some(path) = std::env::var_os("SPELTER_AI_FIXTURES") {
        return Ok(Some(path.into()));
    }
    let dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let path = dir.join("ai.fixtures.json");
    Ok(path.try_exists()?.then_some(path))
}

/// The bindings that local Wrangler cannot provide, by kind, which a
/// local entry module supplies from fixtures instead.
#[derive(Default, Serialize)]
struct StandIns {
    ai: Option<String>,
    searches: Vec<String>,
    indexes: Vec<String>,
}

impl StandIns {
    fn is_empty(&self) -> bool {
        self.ai.is_none() && self.searches.is_empty() && self.indexes.is_empty()
    }
}

/// The bindings, by name, with every name used once. Two fields that
/// reach the same thing share a binding. Every name was checked with
/// [`check_names`](crate::binding::check_names) when the provider split
/// what it was handed.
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
        }
    }
    Ok((bindings, deliveries))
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
        let secrets = dev_vars_file(&dev_vars(&config), secrets)?;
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
        let (mut kv, mut d1, mut r2, mut producers, mut services) =
            (vec![], vec![], vec![], vec![], vec![]);
        let mut stand_ins = StandIns::default();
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
                Binding::Service { service } => {
                    services.push(json!({"binding": name, "service": service}));
                }
                Binding::Ai {} => stand_ins.ai = Some(name.clone()),
                Binding::AiSearch { .. } => stand_ins.searches.push(name.clone()),
                Binding::Vectorize { .. } => stand_ins.indexes.push(name.clone()),
                Binding::SecretsStoreSecret { .. } => {
                    return Err(Error::invalid(format!(
                        "local development cannot read the Secrets Store secret {name}; give the Worker a plain variable in its local stage instead"
                    )));
                }
            }
        }
        // How each queue is delivered is its consumer's, which records it
        // when it is applied (see `deliver`). Until then a batch waits a
        // second at most, so that a local session answers at once.
        let consumers: Vec<Value> = deliveries
            .iter()
            .map(|Delivery::QueueConsumer { queue_name, .. }| {
                Ok(read_delivery(queue_name)?
                    .unwrap_or_else(|| json!({"queue": queue_name, "max_batch_timeout": 1})))
            })
            .collect::<Result<_>>()?;
        let module = std::path::absolute(props.module.path.join("index.js"))?;
        let entry = if stand_ins.is_empty() {
            None
        } else {
            let path = fixtures_path()?;
            let fixtures = path
                .as_deref()
                .map(Fixtures::read)
                .transpose()?
                .unwrap_or_default();
            // Fixture data is parsed as JSON at run time: even
            // "__proto__" is data. It lives only in this local entry.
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
                include_str!("local/ai.mjs")
                    .replace("./handler.js", &module.to_string_lossy().replace('\\', "/"))
            );
            Some((config.with_file_name("entry.js"), source))
        };
        let main = match &entry {
            Some((path, _)) => path.clone(),
            None => module,
        };
        let mut document = json!({
            "name": worker,
            "main": main,
            "compatibility_date": props.compatibility_date,
            "vars": vars,
            "kv_namespaces": kv,
            "d1_databases": d1,
            "r2_buckets": r2,
            "queues": {"producers": producers, "consumers": consumers},
            "services": services,
        });
        // A plain Worker module is already self-contained ES modules + Wasm;
        // skipping esbuild speeds up local Wrangler startup and reloads.
        // Fixture shims import the module by absolute path and still bundle.
        if entry.is_none() {
            document["no_bundle"] = json!(true);
            document["rules"] = json!([
                {"type": "ESModule", "globs": ["**/*.js", "**/*.mjs"]},
                {"type": "CompiledWasm", "globs": ["**/*.wasm"]},
            ]);
        }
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
            entry,
            secrets,
        })
    }

    /// The digest of what Wrangler reads: the configuration and, when
    /// there is one, the local entry with its fixtures.
    /// The digest of the fixtures this Worker answers from, if it answers
    /// from any.
    pub(crate) fn fixtures(&self) -> Result<Option<String>> {
        if self.entry.is_none() {
            return Ok(None);
        }
        fixtures_digest()
    }

    pub(crate) fn digest(&self) -> String {
        digest(
            &self.bytes,
            self.entry.as_ref().map(|(_, source)| source.as_bytes()),
            self.secrets.as_deref(),
        )
    }

    pub(crate) fn write(&self) -> Result<()> {
        if let Some((path, source)) = &self.entry {
            write_atomic(path, source.as_bytes())?;
        }
        // A file left by a write that crashed holds secrets, and maybe
        // ones the Worker is no longer given.
        remove(&dev_vars_temp(&self.config))?;
        match &self.secrets {
            Some(secrets) => write_private(&dev_vars(&self.config), secrets)?,
            None => remove(&dev_vars(&self.config))?,
        }
        write_atomic(&self.config, &self.bytes)
    }

    /// The digest of what is on disk now, to compare with what should be.
    pub(crate) fn digest_on_disk(name: &str) -> Result<Option<String>> {
        let config = worker_config(&std::path::absolute(root())?, name);
        let bytes = match fs::read(&config) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let entry = match fs::read(config.with_file_name("entry.js")) {
            Ok(entry) => Some(entry),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // An entry the configuration does not use is not part of it.
        let uses_entry = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|config| {
                config["main"]
                    .as_str()
                    .map(|main| main.ends_with("/entry.js"))
            })
            .unwrap_or(false);
        let secrets = match fs::read(dev_vars(&config)) {
            Ok(secrets) => Some(secrets),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Some(digest(
            &bytes,
            entry.as_deref().filter(|_| uses_entry),
            secrets.as_deref(),
        )))
    }

    /// Whether the configuration on disk answers from local fixtures.
    pub(crate) fn uses_fixtures(name: &str) -> Result<bool> {
        let config = worker_config(&std::path::absolute(root())?, name);
        Ok(fs::read(&config)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|config| {
                config["main"]
                    .as_str()
                    .map(|main| main.ends_with("/entry.js"))
            })
            .unwrap_or(false))
    }

    /// The name recorded in a configuration on disk, if one is there.
    pub(crate) fn name_on_disk(name: &str) -> Result<Option<String>> {
        let config = worker_config(&std::path::absolute(root())?, name);
        match fs::read(&config) {
            Ok(bytes) => Ok(serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|config| config["name"].as_str().map(str::to_owned))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn delete(name: &str) -> Result<()> {
        let config = worker_config(&std::path::absolute(root())?, name);
        remove(&config.with_file_name("entry.js"))?;
        remove(&dev_vars_temp(&config))?;
        remove(&dev_vars(&config))?;
        remove(&config)
    }
}

/// The digest of the fixture file as it is now: its bytes, valid or not,
/// or nothing when there is none.
pub(crate) fn fixtures_digest() -> Result<Option<String>> {
    let Some(path) = fixtures_path()? else {
        return Ok(Some(Artifact::content_digest("")));
    };
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(Artifact::content_digest(bytes))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(Some(Artifact::content_digest("")))
        }
        Err(e) => Err(e.into()),
    }
}

/// Where a local consumer records how its queue is delivered.
fn delivery_path(queue: &str) -> Result<PathBuf> {
    Ok(std::path::absolute(root())?
        .join("local")
        .join("deliveries")
        .join(format!("{queue}.json")))
}

/// How a local consumer said its queue is delivered, as Wrangler's
/// configuration lists a consumer.
fn read_delivery(queue: &str) -> Result<Option<Value>> {
    match fs::read(delivery_path(queue)?) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Forget how a deleted consumer's queue was delivered.
pub(crate) fn forget_delivery(queue: &str) -> Result<()> {
    remove(&delivery_path(queue)?)
}

/// What a consumer's local stand-in does: record how its queue is
/// delivered, and write it into the configuration of the local Worker
/// that consumes it, where Wrangler reads it. A Worker written again reads
/// the record. The Worker's digest leaves it out, so that a change to a
/// consumer is not a change to its Worker.
pub(crate) fn deliver(props: &crate::queues::ConsumerProps) -> Result<()> {
    let config = worker_config(&std::path::absolute(root())?, &props.script);
    let mut document: Value = match fs::read(&config) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::not_found(format!(
                "the Worker {} that consumes {} has no local configuration. Plan again",
                props.script, props.queue
            )));
        }
        Err(e) => return Err(e.into()),
    };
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

/// What a Worker's configuration is, apart from how its consumers' queues
/// are delivered, which is theirs. `None` for a configuration other than
/// one the provider writes, even by a space, which is a change to repair.
fn without_delivery(config: &[u8]) -> Option<Vec<u8>> {
    let mut document: Value = serde_json::from_slice(config).ok()?;
    if serde_json::to_vec_pretty(&document).ok()? != config {
        return None;
    }
    if let Some(consumers) = document["queues"]["consumers"].as_array_mut() {
        for consumer in consumers {
            *consumer = json!({"queue": consumer["queue"].clone()});
        }
    }
    serde_json::to_vec(&document).ok()
}

fn digest(config: &[u8], entry: Option<&[u8]>, secrets: Option<&[u8]>) -> String {
    // Any other configuration is compared as it is, and differs from
    // every one that was written.
    let mut all = without_delivery(config).unwrap_or_else(|| config.to_vec());
    if let Some(entry) = entry {
        all.push(0);
        all.extend_from_slice(entry);
    }
    // The secrets count by the digest of their file, whose random line
    // keeps it from saying anything of a secret.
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

    /// In local Wrangler the consumer writes how its queue is delivered
    /// into its Worker's configuration: a change to it changes only the
    /// consumer, and a Worker configuration written again keeps it.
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

        // A missing configuration is written again with the consumer's
        // settings.
        std::fs::remove_file(config(&changed)).unwrap();
        let repaired = deploy(5).await;
        assert_eq!(retries(&repaired), 5);
    }

    /// Each secret is quoted so that the dotenv parser Wrangler uses reads
    /// it back as it is, and one it cannot is refused rather than changed.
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
        // Double quotes would turn a literal \n into a line break.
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

    /// In local Wrangler a Worker's secret is in `.dev.vars` beside its
    /// configuration, readable by its owner alone, and in no configuration,
    /// state or plan. A new value is an update that rewrites the file.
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

        // The same secret again changes nothing, the file included.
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

    /// A module whose evidence names these bindings, under `dir`.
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

    /// Deploy `program` locally under `dir` with `module`.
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

    /// `.dev.vars` goes when the Worker stops declaring a secret and when
    /// the Worker is deleted, and so does a file a crashed write left.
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
        // A write that crashed before its rename left its file.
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

    /// The second line of `.dev.vars` is random, so its digest in state
    /// says nothing about the secret; the same secrets keep the file.
    #[test]
    fn the_secrets_file_has_a_random_second_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".dev.vars");
        let secrets =
            super::Secrets::from([("TOKEN".to_owned(), spelter::Secret::new("value".to_owned()))]);
        let first =
            String::from_utf8(super::dev_vars_file(&path, &secrets).unwrap().unwrap()).unwrap();
        let second =
            String::from_utf8(super::dev_vars_file(&path, &secrets).unwrap().unwrap()).unwrap();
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
        let kept = super::dev_vars_file(&path, &secrets).unwrap().unwrap();
        assert_eq!(kept, first.as_bytes(), "the same secrets rewrote the file");
    }

    /// Wrangler's parser turns `\r` and `\r\n` into `\n` wherever they are.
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

    /// A secret named like a Worker's own variable, or like one of its
    /// variables, is refused while the program runs: nothing is written.
    #[tokio::test(flavor = "current_thread")]
    async fn a_name_clash_is_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let module = module_for(
            dir.path(),
            "named",
            &<SpelterNamed as spelter::Bindings<Worker>>::CONTRACT,
        );
        // The namespace does not depend on the Worker, so a deploy that
        // got as far as applying would write it.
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
        // The namespace does not depend on the Worker, so a deploy that
        // got as far as applying would write it.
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
            /// Another namespace, whose binding is named as the first's.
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

    /// A secret binding whose text the program holds, under one name for
    /// every instance of the type.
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

    /// Two namespaces, or two secrets the program holds, under one binding
    /// name look alike while the program runs only by value, which a
    /// deploy supplies. Compared by what each is declared from, they are
    /// refused then, before anything is written.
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

    /// A binding is a JavaScript identifier, which does not start with a
    /// digit.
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
