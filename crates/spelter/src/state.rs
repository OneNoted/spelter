//! Where spelter remembers what it deployed.
//!
//! Every deploy compares the program with the state of the last deploy and
//! applies the difference. State is kept per stack and stage, one record per
//! resource.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result, ResultExt};

/// Where a resource is in its lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// A create started and has not been confirmed.
    Creating,
    /// The resource exists and matches `props`.
    Created,
    /// An update started and has not been confirmed. `props` and `attrs`
    /// are still those of the last successful deploy.
    Updating,
    /// A replacement is being created. The generation it replaces is in
    /// `old`.
    Replacing,
    /// A delete started and has not been confirmed.
    Deleting,
}

/// A generation of a resource that has been replaced and still has to be
/// deleted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Generation {
    /// The instance ID of the replaced generation.
    pub instance_id: String,
    /// The props it was deployed with.
    pub props: Value,
    /// Its attributes, if its create was ever confirmed.
    pub attrs: Option<Value>,
    /// The resources it depended on.
    #[serde(default)]
    pub upstream: Vec<String>,
    /// It cannot exist beside its replacement, so it is deleted before the
    /// replacement is created.
    #[serde(default)]
    pub delete_first: bool,
}

/// What spelter knows about one deployed resource.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResourceState {
    /// The fully qualified name: the namespace path and the logical ID.
    pub fqn: String,
    /// The logical ID.
    pub id: String,
    /// The resource type, for example `AWS.S3.Bucket`.
    #[serde(rename = "type")]
    pub resource_type: String,
    /// Identifies this instance. Changes when the resource is replaced.
    pub instance_id: String,
    /// Where the resource is in its lifecycle.
    pub status: Status,
    /// The resolved props of the last successful deploy, or of the create
    /// in progress.
    pub props: Value,
    /// The resolved bindings that go with `props`.
    #[serde(default)]
    pub bindings: Vec<Value>,
    /// The attributes the provider returned.
    pub attrs: Option<Value>,
    /// The resources this one depends on.
    #[serde(default)]
    pub upstream: Vec<String>,
    /// Keep the cloud object when the resource is removed.
    #[serde(default)]
    pub retain: bool,
    /// Replaced generations that still have to be deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub old: Vec<Generation>,
}

/// A place to keep state. Implement it to store state somewhere shared, so
/// a team and its CI deploy from the same record.
pub trait StateStore: Send + Sync + 'static {
    /// Every resource record of a stage.
    fn list<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ResourceState>>>;

    /// Write one resource record, replacing any earlier one.
    fn put<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        state: &'a ResourceState,
    ) -> BoxFuture<'a, Result<()>>;

    /// Remove one resource record. Removing a missing record succeeds.
    fn remove<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        fqn: &'a str,
    ) -> BoxFuture<'a, Result<()>>;

    /// The outputs the stack program returned on the last deploy.
    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>>>;

    /// Record the stack outputs, or clear them with `None`.
    fn put_outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        outputs: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<()>>;

    /// The stages of a stack that have state.
    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>>;
}

/// State on the local disk, one JSON file per resource:
/// `.spelter/state/{stack}/{stage}/{fqn}.json`.
///
/// This is the default. It suits one person; a team needs a shared store.
pub struct LocalState {
    root: PathBuf,
}

impl LocalState {
    /// State under `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        LocalState { root: root.into() }
    }

    /// State under `$SPELTER_DIR/state`, or `.spelter/state` in the working
    /// directory.
    pub fn from_env() -> Self {
        let directory = std::env::var_os("SPELTER_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".spelter"));
        LocalState::new(directory.join("state"))
    }

    fn stage_directory(&self, stack: &str, stage: &str) -> PathBuf {
        self.root.join(stack).join(stage)
    }

    fn resource_path(&self, stack: &str, stage: &str, fqn: &str) -> PathBuf {
        self.stage_directory(stack, stage)
            .join("resources")
            .join(format!("{}.json", fqn.replace('/', "__")))
    }
}

async fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let temporary = path.with_extension("json.tmp");
    tokio::fs::write(&temporary, contents).await?;
    tokio::fs::rename(&temporary, path).await?;
    Ok(())
}

async fn remove_if_present(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn read_directory(path: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = match tokio::fs::read_dir(path).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        paths.push(entry.path());
    }
    paths.sort();
    Ok(paths)
}

impl StateStore for LocalState {
    fn list<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ResourceState>>> {
        Box::pin(async move {
            let directory = self.stage_directory(stack, stage).join("resources");
            let mut states = Vec::new();
            for path in read_directory(&directory).await? {
                if path.extension().is_none_or(|extension| extension != "json") {
                    continue;
                }
                let contents = tokio::fs::read(&path).await?;
                let state: ResourceState = serde_json::from_slice(&contents)
                    .with_context(|| format!("reading state file {}", path.display()))?;
                states.push(state);
            }
            Ok(states)
        })
    }

    fn put<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        state: &'a ResourceState,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let path = self.resource_path(stack, stage, &state.fqn);
            let contents = serde_json::to_vec_pretty(state)?;
            write_atomically(&path, &contents)
                .await
                .with_context(|| format!("writing state file {}", path.display()))
        })
    }

    fn remove<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        fqn: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { remove_if_present(&self.resource_path(stack, stage, fqn)).await })
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>>> {
        Box::pin(async move {
            let path = self.stage_directory(stack, stage).join("outputs.json");
            match tokio::fs::read(&path).await {
                Ok(contents) => Ok(Some(serde_json::from_slice(&contents)?)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
    }

    fn put_outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        outputs: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let path = self.stage_directory(stack, stage).join("outputs.json");
            match outputs {
                Some(outputs) => {
                    write_atomically(&path, &serde_json::to_vec_pretty(outputs)?).await
                }
                None => remove_if_present(&path).await,
            }
        })
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let mut stages = Vec::new();
            for path in read_directory(&self.root.join(stack)).await? {
                let has_resources = !read_directory(&path.join("resources")).await?.is_empty();
                if let (true, Some(name)) = (has_resources, path.file_name()) {
                    stages.push(name.to_string_lossy().into_owned());
                }
            }
            Ok(stages)
        })
    }
}

type StageKey = (String, String);

/// State held in memory, for tests.
#[derive(Default)]
pub struct MemoryState {
    resources: Mutex<BTreeMap<StageKey, BTreeMap<String, ResourceState>>>,
    outputs: Mutex<BTreeMap<StageKey, Value>>,
}

impl MemoryState {
    /// An empty store.
    pub fn new() -> Self {
        MemoryState::default()
    }
}

fn poisoned<T>(_: T) -> Error {
    Error::msg("the in-memory state store was poisoned by a panic")
}

impl StateStore for MemoryState {
    fn list<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ResourceState>>> {
        Box::pin(async move {
            let resources = self.resources.lock().map_err(poisoned)?;
            Ok(resources
                .get(&(stack.to_string(), stage.to_string()))
                .map(|stage| stage.values().cloned().collect())
                .unwrap_or_default())
        })
    }

    fn put<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        state: &'a ResourceState,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut resources = self.resources.lock().map_err(poisoned)?;
            resources
                .entry((stack.to_string(), stage.to_string()))
                .or_default()
                .insert(state.fqn.clone(), state.clone());
            Ok(())
        })
    }

    fn remove<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        fqn: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut resources = self.resources.lock().map_err(poisoned)?;
            if let Some(stage) = resources.get_mut(&(stack.to_string(), stage.to_string())) {
                stage.remove(fqn);
            }
            Ok(())
        })
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>>> {
        Box::pin(async move {
            let outputs = self.outputs.lock().map_err(poisoned)?;
            Ok(outputs
                .get(&(stack.to_string(), stage.to_string()))
                .cloned())
        })
    }

    fn put_outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        value: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut outputs = self.outputs.lock().map_err(poisoned)?;
            let key = (stack.to_string(), stage.to_string());
            match value {
                Some(value) => {
                    outputs.insert(key, value.clone());
                }
                None => {
                    outputs.remove(&key);
                }
            }
            Ok(())
        })
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let resources = self.resources.lock().map_err(poisoned)?;
            Ok(resources
                .iter()
                .filter(|((name, _), records)| name == stack && !records.is_empty())
                .map(|((_, stage), _)| stage.clone())
                .collect())
        })
    }
}

impl<S: StateStore + ?Sized> StateStore for std::sync::Arc<S> {
    fn list<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ResourceState>>> {
        (**self).list(stack, stage)
    }

    fn put<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        state: &'a ResourceState,
    ) -> BoxFuture<'a, Result<()>> {
        (**self).put(stack, stage, state)
    }

    fn remove<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        fqn: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        (**self).remove(stack, stage, fqn)
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>>> {
        (**self).outputs(stack, stage)
    }

    fn put_outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        outputs: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<()>> {
        (**self).put_outputs(stack, stage, outputs)
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        (**self).stages(stack)
    }
}
