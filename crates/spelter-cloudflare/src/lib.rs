//! Rust Workers on Cloudflare. [`Wrangler`] and [`Worker`] only write
//! local configurations. [`WorkerScript`] and [`CustomDomain`] use the
//! Cloudflare API to publish a pinned build and attach an exact hostname.

mod contract;
mod dev;
mod local;
mod remote;
pub use remote::*;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::json;
use spelter::{
    Apply, Artifact, Delete, Error, Forecast, Found, Identity, NameOptions, Observe, Planning,
    Provider, prelude::*,
};

#[derive(Default, Clone)]
pub struct Wrangler;

#[spelter::attrs]
pub struct WorkerAttrs {
    /// Local service name. Can also be used in a service binding.
    pub name: String,
    /// The generated Wrangler configuration.
    pub config: String,
    pub config_digest: String,
    pub bundle_digest: String,
}

#[spelter::resource("Cloudflare.Worker", attrs=WorkerAttrs,provider=Wrangler)]
pub struct Worker {
    /// Directory emitted by worker-build.
    #[prop(required)]
    pub bundle: Artifact,
    /// Bind one independent local namespace per name.
    pub kv: Vec<String>,
    /// Local databases and buckets use fresh identifiers, never live resource IDs.
    pub databases: Vec<String>,
    pub buckets: Vec<String>,
    pub producers: Vec<String>,
    /// For each name, bind a producer and deliver its batches to this Worker.
    pub queues: Vec<String>,
    /// Other local Workers, by binding name.
    pub services: BTreeMap<String, String>,
    /// Public variables, static assets and execution limits used by a Website.
    pub vars: BTreeMap<String, String>,
    pub assets: Option<Artifact>,
    pub cpu_ms: Option<u32>,
    pub subrequests: Option<u32>,
    /// Wrangler compatibility date.
    #[prop(required)]
    pub compatibility_date: String,
}
spelter::manages!(Wrangler:Worker);

fn name(id: Identity<'_>) -> String {
    id.physical_name_with(&NameOptions::default().lowercase().max_length(60))
}

fn local_dir() -> PathBuf {
    std::env::var_os("SPELTER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".spelter"))
}

fn config_path(id: Identity<'_>) -> Result<PathBuf> {
    Ok(worker_config(&std::path::absolute(local_dir())?, name(id)))
}

fn worker_config(root: &Path, name: impl AsRef<Path>) -> PathBuf {
    root.join("workers").join(name).join("wrangler.json")
}

fn validate(props: &WorkerProps) -> Result<()> {
    if !props.bundle.path.join("index.js").is_file() || !props.bundle.is_current()? {
        return Err(Error::invalid(
            "Worker bundle is missing or changed. Run the build action again",
        ));
    }
    if let Some(assets) = &props.assets
        && !assets.is_current()?
    {
        return Err(Error::invalid(
            "the local Worker assets changed during the build",
        ));
    }
    let mut seen = BTreeSet::new();
    for key in props
        .kv
        .iter()
        .chain(&props.databases)
        .chain(&props.buckets)
        .chain(&props.producers)
        .chain(&props.queues)
        .chain(props.services.keys())
        .chain(props.vars.keys())
    {
        if key.is_empty()
            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !seen.insert(key)
        {
            return Err(Error::invalid(format!(
                "invalid or repeated Worker binding {key:?}"
            )));
        }
    }
    Ok(())
}

fn config(id: Identity<'_>, props: &WorkerProps) -> Result<Vec<u8>> {
    validate(props)?;
    let worker = name(id);
    let mut kv = Vec::new();
    for binding in &props.kv {
        let hash = spelter::Artifact::content_digest(format!("{worker}/{binding}"));
        kv.push(json!({"binding":binding,"id": &hash[..32]}));
    }
    let databases: Vec<_> = props.databases.iter().map(|binding| {
        let hash = spelter::Artifact::content_digest(format!("{worker}/{binding}"));
        json!({"binding":binding, "database_name":format!("{worker}-{}", &hash[..12]), "database_id":&hash[..32]})
    }).collect();
    let buckets: Vec<_> = props
        .buckets
        .iter()
        .map(|binding| {
            let hash = spelter::Artifact::content_digest(format!("{worker}/{binding}"));
            json!({"binding":binding, "bucket_name":format!("local-{}", &hash[..24])})
        })
        .collect();
    let mut producers = Vec::new();
    let mut consumers = Vec::new();
    for binding in props.queues.iter().chain(&props.producers) {
        let hash = spelter::Artifact::content_digest(format!("{worker}/{binding}"));
        let queue = format!("{worker}-{}", &hash[..12]);
        producers.push(json!({"binding":binding,"queue":queue}));
        if props.queues.contains(binding) {
            consumers.push(json!({"queue":queue,"max_batch_timeout":1}));
        }
    }
    let services: Vec<_> = props
        .services
        .iter()
        .map(|(binding, service)| json!({"binding":binding,"service":service}))
        .collect();
    let mut config = json!({
        "name":worker,
        "main":std::path::absolute(props.bundle.path.join("index.js"))?,
        "compatibility_date":props.compatibility_date,
        "kv_namespaces":kv,
        "d1_databases":databases,
        "r2_buckets":buckets,
        "queues":{"producers":producers,"consumers":consumers},
        "services":services,
        "vars":props.vars,
    });
    if let Some(assets) = &props.assets {
        config["assets"] = json!({"directory": std::path::absolute(&assets.path)?});
    }
    if let Some(ms) = props.cpu_ms {
        config["limits"]["cpu_ms"] = json!(ms);
    }
    if let Some(count) = props.subrequests {
        config["limits"]["subrequests"] = json!(count);
    }
    Ok(serde_json::to_vec_pretty(&config)?)
}

fn attrs(id: Identity<'_>, props: &WorkerProps, bytes: &[u8]) -> Result<WorkerAttrs> {
    Ok(WorkerAttrs {
        name: name(id),
        config: config_path(id)?.to_string_lossy().into_owned(),
        config_digest: spelter::Artifact::content_digest(bytes),
        bundle_digest: props.bundle.digest.clone(),
    })
}

fn worker_description(r: &spelter::Inspection<'_>, fields: &[&str]) -> spelter::Description {
    let mut access = serde_json::Map::new();
    for &field in fields {
        if let Some(value) = r.props.get(field) {
            access.insert(field.into(), value.clone());
        }
    }
    let mut description = spelter::Description {
        access: Some(serde_json::Value::Object(access)),
        ..Default::default()
    };
    for key in ["bundle", "assets"] {
        if let Some(digest) = r.props[key]["digest"].as_str() {
            description.artifacts.insert(key.into(), digest.into());
        } else if key == "bundle" || !r.props[key].is_null() {
            description.unpinned.push(key.into());
        }
    }
    description
}

impl Provider<Worker> for Wrangler {
    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        worker_description(
            r,
            &[
                "kv",
                "databases",
                "buckets",
                "producers",
                "queues",
                "services",
            ],
        )
    }
    fn physical_key(&self, id: Identity<'_>, _: &WorkerProps) -> Result<String> {
        Ok(name(id))
    }

    async fn plan(&self, request: Planning<'_, Worker>) -> Result<Forecast<Worker>> {
        let forecast = request
            .forecast()
            .know(|w| &w.name, &name(request.identity));
        Ok(match request.props {
            Some(props) => forecast.attrs(&attrs(
                request.identity,
                props,
                &config(request.identity, props)?,
            )?),
            None => forecast,
        })
    }

    async fn observe(&self, request: Observe<'_, Worker>) -> Result<Option<Found<WorkerAttrs>>> {
        let path = config_path(request.identity)?;
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut observed = attrs(request.identity, request.props, &bytes)?;
        observed.bundle_digest = request.props.bundle.current_digest()?.unwrap_or_default();
        let ours = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .is_some_and(|doc| doc["name"] == observed.name);
        Ok(Some(if ours {
            Found::Owned(observed)
        } else {
            Found::Unowned(observed)
        }))
    }

    async fn apply(&self, request: Apply<'_, Worker>) -> Result<WorkerAttrs> {
        let props = request.props;
        let bytes = config(request.identity, props)?;
        let path = config_path(request.identity)?;
        std::fs::create_dir_all(path.parent().unwrap())?;
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, &bytes)?;
        std::fs::rename(temp, path)?;
        attrs(request.identity, props, &bytes)
    }

    async fn delete(&self, request: Delete<'_, Worker>) -> Result<()> {
        let path = config_path(request.identity)?;
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
