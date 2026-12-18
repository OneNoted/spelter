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
    /// The declared types that callers bind as `Service<T>`, by the
    /// Service's name: what to add when one is missing.
    pub named: BTreeMap<String, String>,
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
/// [`Namespace::stage`] creates a dedicated namespace. Kubernetes deletes
/// everything in a namespace with it, so a dedicated namespace is kept
/// when its stage is destroyed if the program declares in it something
/// that is kept, such as a PersistentVolumeClaim. One that holds only what
/// can be recreated goes with its stage. [`destroy`](Namespace::destroy)
/// lets it go whatever it holds, and [`retain`](Namespace::retain) keeps
/// it. Use [`Namespace::existing`] when another team or stack owns the
/// namespace.
///
/// A plan that deletes a namespace reads from the cluster what holds data
/// in it, and names each object under the deletion. It is refused while
/// the namespace holds an object the plan keeps, whichever value or scope
/// declared it, and while it holds data the stack never declared, such as
/// a StatefulSet's claims, unless the namespace was declared with
/// `destroy`.
///
/// What a stage kept can be taken back: deploying it again is refused until
/// the deploy says `--adopt`, which takes back the namespace and the
/// objects in it that this stack and stage wrote.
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
    /// What is declared in it and kept on removal, by its ID, with the
    /// reason it is kept.
    kept: Vec<(String, &'static str)>,
}

/// The policy a resource is added with: its own choice, else whichever of
/// its scope's and its type's keeps more, as `Scope::add` decides it.
fn effective(
    own: Option<RemovalPolicy>,
    scope: RemovalPolicy,
    default: RemovalPolicy,
) -> RemovalPolicy {
    use RemovalPolicy::{Destroy, Protect, Retain};
    own.unwrap_or(match (scope, default) {
        (Protect, _) | (_, Protect) => Protect,
        (Retain, _) | (_, Retain) => Retain,
        (Destroy, Destroy) => Destroy,
    })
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
    /// It goes with its stage unless the program declares in it something
    /// that is kept: then it is kept too, since deleting it would delete
    /// that. [`destroy`](Self::destroy) and [`protect`](Self::protect)
    /// choose otherwise.
    #[track_caller]
    pub fn dedicated(cx: &Scope, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let manifest =
            Manifest::new(json!({"apiVersion":"v1","kind":"Namespace","metadata":{"name":name}}))?;
        let ns = Self::new(cx, name.clone(), Some(cx.reference::<Object>("Namespace")));
        let (scope, removal) = (at_caller(cx), ns.removal.clone());
        // Everything declared in the namespace is declared while the
        // program runs, before this. What a workload declares with it once
        // the program has settled follows the workload.
        //
        // The invariant: a plan never calls retained an object inside a
        // namespace that the same plan deletes. A namespace that something
        // kept is declared in is kept too, and one declared to go refuses
        // to hold anything kept.
        cx.on_settle(move || {
            let removal = removal.lock().unwrap();
            let kept = &removal.kept;
            if removal.chosen == Some(RemovalPolicy::Destroy) && !kept.is_empty() {
                let kept = kept
                    .iter()
                    .map(|(id, why)| format!("{id} ({why})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "namespace {name} is declared to go with its stage (.destroy()), and Kubernetes deletes everything in it with it, but {kept} in it would be kept on removal: a plan would call them retained while the namespace's deletion takes them. Keep the namespace, or let them go: say .destroy() on the namespace before adding to it, and on whatever keeps itself or is kept by its scope"
                );
            }
            let namespace = Object::new("Namespace", manifest)
                .adopt_if(false)
                .kept_by_default(!kept.is_empty());
            scope.add(match removal.chosen {
                Some(RemovalPolicy::Destroy) => namespace.destroying_contents().destroy(),
                Some(policy) => removal_policy(namespace, policy),
                None => namespace,
            });
            Ok(())
        });
        Ok(ns)
    }

    /// Delete a dedicated namespace, and everything in it, when its stage
    /// is destroyed or it is removed, even if what is in it holds data. For
    /// a stage whose data may go with it, such as a demo. What holds data
    /// in it then goes too, and a plan lists each with what it holds,
    /// rather than call one retained that the namespace's deletion takes
    /// anyway: what the program declares, and what it never declared, such
    /// as the claims of a StatefulSet, read from the cluster. Say it when
    /// the namespace is created, before anything is added to it. Something
    /// in it that the program keeps by its own choice, or its scope's, is
    /// refused.
    pub fn destroy(self) -> Self {
        self.removal_policy(RemovalPolicy::Destroy)
    }

    /// Keep a dedicated namespace, and everything in it, when its stage is
    /// destroyed or it is removed, whatever it holds.
    pub fn retain(self) -> Self {
        self.removal_policy(RemovalPolicy::Retain)
    }

    /// Refuse to delete or replace a dedicated namespace.
    pub fn protect(self) -> Self {
        self.removal_policy(RemovalPolicy::Protect)
    }

    fn removal_policy(self, policy: RemovalPolicy) -> Self {
        self.removal.lock().unwrap().chosen = Some(policy);
        self
    }

    /// Note something declared in this namespace with its own policy, if it
    /// chose one, and its type's default.
    fn note(&self, id: &str, own: Option<RemovalPolicy>, default: RemovalPolicy) {
        if effective(own, self.cx.removal_policy(), default) == RemovalPolicy::Destroy {
            return;
        }
        let why = match own {
            Some(RemovalPolicy::Protect) => "protected",
            Some(_) => "retained",
            None if default != RemovalPolicy::Destroy => "holds data",
            None => "kept by its scope",
        };
        self.removal.lock().unwrap().kept.push((id.to_owned(), why));
    }

    /// An object declared in this namespace. In a namespace declared to go,
    /// what holds data goes with it unless it chose for itself.
    pub(crate) fn follow(&self, object: Object) -> Object {
        let own = object.declaration().removal();
        let object = match self.removal.lock().unwrap().chosen {
            Some(RemovalPolicy::Destroy) if own.is_none() && object.holds_data() => {
                object.destroy()
            }
            _ => object,
        };
        let own = object.declaration().removal();
        self.note(object.declaration().id(), own, object.default_removal());
        object
    }

    /// A workload declared in this namespace, with its own policy if it
    /// chose one. What goes with it follows it.
    pub(crate) fn note_workload(&self, id: &str, own: Option<RemovalPolicy>) {
        self.note(id, own, RemovalPolicy::Destroy);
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
    ///
    /// The object is added at once. To move one that a resource of the
    /// stack already holds to this ID, name its former ID on what this
    /// returns: `ns.apply("files", claim)?.renamed_from("data")`.
    #[track_caller]
    pub fn apply(&self, id: &str, object: impl Serialize) -> Result<Applied> {
        let handle = self.object(&self.cx, id, serde_json::to_value(object)?, vec![])?;
        Ok(self.applied(handle))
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
    ) -> Result<Applied> {
        let manifest = self.manifest(id, serde_json::to_value(object)?)?;
        let object = Object::new(id, manifest).after(self.parent.iter().map(|p| &p.name));
        let handle = self.cx.add(self.follow(removal_policy(object, removal)));
        Ok(self.applied(handle))
    }

    fn applied(&self, handle: Handle<Object>) -> Applied {
        Applied {
            handle,
            cx: self.cx.clone(),
        }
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
        let name = named("ConfigMap", id)?;
        let handle = Handle::from(self.apply(
            id,
            json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":name},"data":data}),
        )?);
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

/// An object that [`Namespace::apply`] added, and its handle.
#[derive(Clone)]
pub struct Applied {
    handle: Handle<Object>,
    cx: Scope,
}

impl Applied {
    /// The object a resource of this stack had under a previous ID, as
    /// [`ResourceExt::renamed_from`](spelter::ResourceExt::renamed_from)
    /// names it: relative to the namespace's scope, or from the stack root
    /// after a leading slash. The object moves to this ID and is not
    /// replaced. Call it again for an older ID.
    #[track_caller]
    pub fn renamed_from(self, previous: impl Into<String>) -> Self {
        self.cx.renamed_from(&self.handle, previous);
        self
    }
}

impl std::ops::Deref for Applied {
    type Target = Handle<Object>;
    fn deref(&self) -> &Handle<Object> {
        &self.handle
    }
}

impl From<Applied> for Handle<Object> {
    fn from(applied: Applied) -> Self {
        applied.handle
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

/// The Kubernetes name of an object whose ID is its name. An ID that is
/// not a valid name is refused rather than changed.
pub(crate) fn named(kind: &str, id: &str) -> Result<String> {
    if !crate::manifest::dns_label(id) {
        bail!(
            "the {kind} ID {id:?} is its Kubernetes name, so it must be a DNS label: 1 to 63 lowercase letters, digits and '-', starting and ending with a letter or digit"
        );
    }
    Ok(id.to_owned())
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
