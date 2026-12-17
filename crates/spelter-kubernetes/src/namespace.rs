use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use serde::Serialize;
use serde_json::{Value, json};
use spelter::{Handle, Output, RemovalPolicy, Resource, ResourceExt, Result, Scope, bail};

use crate::{Manifest, Object, RandomSecret};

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
    /// Jobs that the program's other workloads wait for.
    pub first: Vec<Handle<Object>>,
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
/// deletes objects added outside this stack, and every claim's data in it,
/// so it is retained when its stage is destroyed unless the program says
/// otherwise with [`destroy`](Namespace::destroy). Use
/// [`Namespace::existing`] when another team or stack owns the namespace.
///
/// Workloads may bind ConfigMaps, Secrets and Services declared later in
/// the program. Spelter completes them once the program has finished, at
/// the step that settles what it declared ([`Scope::on_settle`]).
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
    /// What the program chose for a dedicated namespace's removal. It is
    /// declared once the program has finished, with this choice.
    removal: Arc<Mutex<Removal>>,
}

#[derive(Default)]
struct Removal {
    chosen: Option<RemovalPolicy>,
    /// Something that holds data was declared in it.
    holds_data: bool,
}

impl Namespace {
    /// Borrow an existing namespace. Spelter manages only the objects
    /// that you add inside it.
    pub fn existing(cx: &Scope, name: impl Into<String>) -> Self {
        Self::new(cx, name.into(), None)
    }

    fn new(cx: &Scope, name: String, parent: Option<Handle<Object>>) -> Self {
        Self {
            cx: cx.clone(),
            name,
            parent,
            catalog: Arc::default(),
            removal: Arc::default(),
        }
    }

    /// Own the namespace, including Kubernetes' cascading deletion of
    /// **everything** in it. Use only for a namespace dedicated to the stack.
    /// It is retained when its stage is destroyed, unless the program says
    /// otherwise with [`destroy`](Self::destroy).
    #[track_caller]
    pub fn dedicated(cx: &Scope, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let manifest =
            Manifest::new(json!({"apiVersion":"v1","kind":"Namespace","metadata":{"name":name}}))?;
        let ns = Self::new(cx, name, Some(cx.reference::<Object>("Namespace")));
        let (scope, removal) = (at_caller(cx), ns.removal.clone());
        cx.on_settle(move || {
            let namespace = Object::new("Namespace", manifest).adopt_if(false);
            let chosen = removal.lock().unwrap().chosen;
            scope.add(match chosen {
                Some(policy) => removal_policy(namespace, policy),
                None => namespace,
            });
            Ok(())
        });
        Ok(ns)
    }

    /// Delete a dedicated namespace, and everything in it, when its stage
    /// is destroyed or it is removed, instead of retaining it. For a stage
    /// whose data may go with it, such as a demo. What holds data in it
    /// then goes too, and a plan lists each, rather than call one retained
    /// that the namespace's deletion takes anyway. Say it when the
    /// namespace is created, before anything is added to it.
    pub fn destroy(self) -> Self {
        self.removal_policy(RemovalPolicy::Destroy)
    }

    /// Refuse to delete or replace a dedicated namespace.
    pub fn protect(self) -> Self {
        self.removal_policy(RemovalPolicy::Protect)
    }

    fn removal_policy(self, policy: RemovalPolicy) -> Self {
        let mut removal = self.removal.lock().unwrap();
        if removal.holds_data && policy == RemovalPolicy::Destroy {
            let name = self.name.clone();
            self.cx.on_settle(move || {
                bail!("namespace {name} is to be destroyed, but something that holds data was added to it first and would be retained while the namespace takes it. Say .destroy() when you create the namespace, before you add to it")
            });
        }
        removal.chosen = Some(policy);
        drop(removal);
        self
    }

    /// An object declared in this namespace. In a namespace that may go,
    /// what holds data goes with it.
    pub(crate) fn follow(&self, object: Object) -> Object {
        if !object.holds_data() {
            return object;
        }
        let mut removal = self.removal.lock().unwrap();
        removal.holds_data = true;
        match removal.chosen {
            Some(RemovalPolicy::Destroy) => object.destroy(),
            _ => object,
        }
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
        if name.len() > 253 || !name.split('.').all(crate::manifest::dns_label) {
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
    /// Use Object::new directly for cluster-wide resources. An object whose
    /// deletion loses data is retained when it is removed; see [`Object`].
    #[track_caller]
    pub fn apply(&self, id: &str, object: impl Serialize) -> Result<Handle<Object>> {
        self.object(&self.cx, id, serde_json::to_value(object)?, vec![])
    }

    /// [`apply`](Self::apply), with the object's removal policy chosen
    /// here. `ns.apply_with("cache", claim, RemovalPolicy::Destroy)`
    /// deletes a claim, and the data on it, when it is removed.
    #[track_caller]
    pub fn apply_with(
        &self,
        id: &str,
        object: impl Serialize,
        removal: RemovalPolicy,
    ) -> Result<Handle<Object>> {
        let manifest = self.manifest(id, serde_json::to_value(object)?)?;
        let object = Object::new(id, manifest).after(self.parent.iter().map(|p| &p.name));
        Ok(self.cx.add(removal_policy(self.follow(object), removal)))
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

    /// Declare an object in this namespace, on `cx`.
    #[track_caller]
    pub(crate) fn object(
        &self,
        cx: &Scope,
        id: &str,
        object: Value,
        mut deps: Vec<Output<String>>,
    ) -> Result<Handle<Object>> {
        let manifest = self.manifest(id, object)?;
        if let Some(parent) = &self.parent {
            deps.push(parent.name.clone());
        }
        Ok(cx.add(self.follow(Object::new(id, manifest).after(deps))))
    }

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
}

/// The object with the removal policy the program chose for it.
fn removal_policy(object: Object, policy: RemovalPolicy) -> Object {
    match policy {
        RemovalPolicy::Destroy => object.destroy(),
        RemovalPolicy::Retain => object.retain(),
        RemovalPolicy::Protect => object.protect(),
    }
}

/// The scope, remembering the caller's source location for what is
/// declared on it later, at the settle step. A deploy reports the location
/// beside each resource. A pod's program reports nothing.
#[track_caller]
pub(crate) fn at_caller(cx: &Scope) -> Scope {
    #[cfg(not(spelter_function))]
    return cx.at_caller();
    #[cfg(spelter_function)]
    cx.clone()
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
