use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
};

use serde::Serialize;
use serde_json::{Value, json};
use spelter::{
    Data, Declaration, Error, Given, Handle, Input, Output, Resource, ResourceExt, Result, Scope,
    bail,
};

use crate::{Kubernetes, Manifest, Object, ObjectAttrs, ObjectProps, RandomSecret};

/// Handles and public keys for resources in this namespace. Bindings use
/// these to check a key or port while declaring, before reaching an API.
#[derive(Default)]
pub(crate) struct Catalog {
    pub services: BTreeMap<String, Service>,
    pub secrets: BTreeMap<String, Keys<RandomSecret>>,
    pub configs: BTreeMap<String, Keys<Object>>,
    /// ConfigMaps that another owner manages, borrowed by name.
    pub borrowed_configs: BTreeSet<String>,
    /// The requested rotation of generated Secrets, by name.
    pub rotations: BTreeMap<String, u32>,
}

impl Catalog {
    /// The Kubernetes name of a Secret. A generated Secret at rotation N
    /// is a new object named `NAME.rN`, so that pods never see the old
    /// value under the new name, even from kubelet's cache.
    pub(crate) fn secret_name(&self, name: &str) -> String {
        match self.rotations.get(name) {
            Some(rotation) if *rotation > 0 && self.secrets.contains_key(name) => {
                format!("{name}.r{rotation}")
            }
            _ => name.to_owned(),
        }
    }
}

type Task = Box<dyn FnOnce(&Catalog) + Send>;

/// Work that needs every declaration in the namespace, such as finding the
/// ConfigMap a workload binds. It runs when the last clone of the namespace
/// is dropped: after the stack program returns and before Spelter collects
/// its declarations. Declaration order therefore does not matter.
pub(crate) struct Deferred {
    catalog: Arc<Mutex<Catalog>>,
    tasks: Mutex<Vec<Task>>,
}

impl Deferred {
    pub(crate) fn push(&self, task: Task) {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        let tasks = std::mem::take(self.tasks.get_mut().unwrap_or_else(PoisonError::into_inner));
        let catalog = self.catalog.lock().unwrap_or_else(PoisonError::into_inner);
        for task in tasks {
            task(&catalog);
        }
    }
}

/// Where deferred work declares objects. It holds no handle to the
/// namespace itself, which would keep the namespace from ever dropping.
#[derive(Clone)]
pub(crate) struct Place {
    pub name: String,
    pub parent: Option<Handle<Object>>,
}

impl Place {
    pub(crate) fn manifest(&self, id: &str, mut object: Value) -> Result<Manifest> {
        if !object.is_object() || !(object["metadata"].is_null() || object["metadata"].is_object())
        {
            bail!("expected a Kubernetes object with metadata");
        }
        if object["metadata"]
            .get("namespace")
            .is_some_and(|ns| ns != &self.name)
        {
            bail!("cannot deploy {id} outside namespace {}", self.name);
        }
        object["metadata"]["namespace"] = json!(self.name);
        Manifest::new(object)
    }

    #[track_caller]
    pub(crate) fn bound(
        &self,
        cx: &Scope,
        id: &str,
        manifest: Input<Manifest>,
        mut deps: Vec<Output<String>>,
        bindings: Given,
    ) -> Result<Handle<Object>> {
        if let Some(parent) = &self.parent {
            deps.push(parent.name.clone());
        }
        let mut declaration = Object::new(id, manifest).after(deps);
        declaration.declaration_mut().bind(bindings);
        Ok(cx.add(declaration))
    }

    /// Fail collection with an error found by deferred work. The stack
    /// records the error that `given` returns under the declaration's ID.
    /// A placeholder keeps the handle that `deploy` already returned from
    /// adding a second, vaguer error about a missing declaration.
    pub(crate) fn report(&self, cx: &Scope, id: &str, name: &str, error: Error) {
        let placeholder = json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":name}});
        if let Ok(manifest) = self.manifest(id, placeholder) {
            cx.add(Object::new(id, manifest));
        }
        self.fail(cx, id, error);
    }

    /// Fail collection with an error under this ID.
    pub(crate) fn fail(&self, cx: &Scope, id: &str, error: Error) {
        cx.add(Unresolved {
            declaration: Declaration::new(id),
            error: error.to_string(),
        });
    }
}

/// A declaration error that could only be found after the program returned.
struct Unresolved {
    declaration: Declaration,
    error: String,
}

impl Resource for Unresolved {
    const TYPE: &'static str = <Object as Resource>::TYPE;
    const ORIGIN: &'static str = <Object as Resource>::ORIGIN;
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
    fn given(&self, _: &Scope) -> Result<Given> {
        Err(Error::invalid(self.error.clone()))
    }
}

// Never reached: collection fails before an unresolved declaration is planned.
impl spelter::Provider<Unresolved> for Kubernetes {
    async fn observe(
        &self,
        _: spelter::Observe<'_, Unresolved>,
    ) -> Result<Option<spelter::Found<ObjectAttrs>>> {
        bail!("an unresolved declaration cannot be observed")
    }
    async fn apply(&self, _: spelter::Apply<'_, Unresolved>) -> Result<ObjectAttrs> {
        bail!("an unresolved declaration cannot be applied")
    }
    async fn delete(&self, _: spelter::Delete<'_, Unresolved>) -> Result<()> {
        bail!("an unresolved declaration cannot be deleted")
    }
}

pub(crate) struct Service {
    pub port: u16,
    pub handle: Option<Handle<Object>>,
}

pub(crate) struct Keys<R: Resource> {
    pub handle: Handle<R>,
    pub keys: BTreeSet<String>,
    pub digest: Option<String>,
}

/// The scope and dependencies of workloads in one Kubernetes namespace.
///
/// [`Namespace::stage`] creates a dedicated namespace. Deleting it also
/// deletes objects added outside this stack. Use [`Namespace::existing`]
/// when another team or stack owns the namespace.
///
/// Workloads may bind ConfigMaps, Secrets and Services declared later in
/// the program. Spelter completes them when the namespace and all its
/// clones are dropped, normally when the program returns. Keeping a clone
/// in a callback leaves the workloads undeclared, and collection fails.
///
/// ```no_run
/// use spelter::prelude::*;
/// use spelter_kubernetes::Namespace;
///
/// fn main() -> App {
///     Stack::new("settings").program(|cx| async move {
///         let ns = Namespace::stage(&cx)?;
///         let page = ns.config_map("page", [("greeting", "Hello")])?;
///         Ok(outputs! { namespace: ns.name(), config: page.name })
///     })
/// }
/// ```
#[derive(Clone)]
pub struct Namespace {
    pub(crate) cx: Scope,
    pub(crate) name: String,
    pub(crate) catalog: Arc<Mutex<Catalog>>,
    pub(crate) parent: Option<Handle<Object>>,
    pub(crate) deferred: Arc<Deferred>,
}

impl Namespace {
    /// Borrow an existing namespace. Spelter manages only the objects
    /// that you add inside it.
    pub fn existing(cx: &Scope, name: impl Into<String>) -> Self {
        Self::new(cx, name.into(), None)
    }

    fn new(cx: &Scope, name: String, parent: Option<Handle<Object>>) -> Self {
        let catalog = Arc::<Mutex<Catalog>>::default();
        Self {
            cx: cx.clone(),
            name,
            parent,
            deferred: Arc::new(Deferred {
                catalog: catalog.clone(),
                tasks: Default::default(),
            }),
            catalog,
        }
    }

    pub(crate) fn place(&self) -> Place {
        Place {
            name: self.name.clone(),
            parent: self.parent.clone(),
        }
    }

    /// Own the namespace, including Kubernetes' cascading deletion of
    /// **everything** in it. Use only for a namespace dedicated to the stack.
    #[track_caller]
    pub fn dedicated(cx: &Scope, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let manifest =
            Manifest::new(json!({"apiVersion":"v1","kind":"Namespace","metadata":{"name":name}}))?;
        let parent = cx.add(Object::new("Namespace", manifest).adopt_if(false));
        Ok(Self::new(cx, name, Some(parent)))
    }

    /// Give each stage a dedicated namespace. Preserve case and separators
    /// in a suffix when normalization might otherwise collapse two names.
    #[track_caller]
    pub fn stage(cx: &Scope) -> Result<Self> {
        // A single dash is unambiguous only when neither part has one.
        // Otherwise hash the delimited pair so a-b/c and a/b-c stay distinct.
        let (stack, stage) = (cx.stack(), cx.stage());
        let separator = if stack.contains('-') || stage.contains('-') {
            '/'
        } else {
            '-'
        };
        Self::dedicated(cx, dns(&format!("{stack}{separator}{stage}")))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Declare a borrowed Service. No operations are performed on it.
    pub fn existing_service(&self, name: &str, port: u16) -> Result<()> {
        if dns(name) != name || port == 0 {
            bail!("invalid Service {name}:{port}");
        }
        let mut catalog = self.catalog.lock().unwrap();
        if catalog.services.contains_key(name) {
            bail!("Service {name} is already registered");
        }
        catalog
            .services
            .insert(name.into(), Service { port, handle: None });
        Ok(())
    }

    /// Borrow a ConfigMap that another owner manages. Bindings may then
    /// refer to it by name. No operations are performed on it, and its
    /// changes do not roll the workloads that read it.
    pub fn existing_config_map(&self, name: &str) -> Result<()> {
        if name.len() > 253 || !name.split('.').all(crate::object::dns_label) {
            bail!("invalid ConfigMap name {name:?}");
        }
        let mut catalog = self.catalog.lock().unwrap();
        if catalog.configs.contains_key(name) {
            bail!("ConfigMap {name} is declared in this stack. Do not also borrow it");
        }
        catalog.borrowed_configs.insert(name.into());
        Ok(())
    }

    /// Apply a typed API object, or raw JSON. The namespace is filled here.
    /// Use Object::new directly for cluster-wide resources.
    #[track_caller]
    pub fn apply(&self, id: &str, object: impl Serialize) -> Result<Handle<Object>> {
        self.add(&self.cx, id, serde_json::to_value(object)?, vec![])
    }

    #[track_caller]
    pub fn config_map(
        &self,
        id: &str,
        entries: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Result<Handle<Object>> {
        let mut data = BTreeMap::<String, String>::new();
        for (key, value) in entries {
            let key = key.into();
            if data.insert(key.clone(), value.into()).is_some() {
                bail!("ConfigMap {id} repeats key {key:?}");
            }
        }
        let name = dns(id);
        let handle = self.apply(
            id,
            json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":name},"data":data}),
        )?;
        let digest = crate::sha(&serde_json::to_vec(&data)?);
        let mut catalog = self.catalog.lock().unwrap();
        if catalog.borrowed_configs.contains(&name) {
            bail!("ConfigMap {name} is borrowed with existing_config_map. Do not also declare it");
        }
        catalog.configs.insert(
            name,
            Keys {
                handle: handle.clone(),
                keys: data.into_keys().collect(),
                digest: Some(digest),
            },
        );
        Ok(handle)
    }

    #[track_caller]
    pub(crate) fn add(
        &self,
        cx: &Scope,
        id: &str,
        object: Value,
        deps: Vec<Output<String>>,
    ) -> Result<Handle<Object>> {
        let manifest = self.manifest(id, object)?;
        self.bound(cx, id, manifest.into(), deps, Given::default())
    }

    pub(crate) fn manifest(&self, id: &str, object: Value) -> Result<Manifest> {
        self.place().manifest(id, object)
    }

    #[track_caller]
    pub(crate) fn bound(
        &self,
        cx: &Scope,
        id: &str,
        manifest: Input<Manifest>,
        deps: Vec<Output<String>>,
        bindings: Given,
    ) -> Result<Handle<Object>> {
        self.place().bound(cx, id, manifest, deps, bindings)
    }
}

pub(crate) fn dns(id: &str) -> String {
    let candidate = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    let trimmed = candidate.trim_matches('-');
    if !trimmed.is_empty() && trimmed.len() <= 63 && trimmed == id {
        return trimmed.to_owned();
    }
    let base = if trimmed.is_empty() {
        "object"
    } else {
        &trimmed[..trimmed.len().min(52)]
    };
    format!("{base}-{}", &crate::sha(id.as_bytes())[..10])
}
