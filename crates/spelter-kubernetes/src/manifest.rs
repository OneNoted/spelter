//! A Kubernetes object as the program declares it. The running pod has
//! these too: the program that declares them runs there to find its code.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter::{Data, Declaration, Error, Input, RemovalPolicy, Resource, Result, bail};

use crate::Kubernetes;

pub(crate) const OWNER: &str = "spelter.run/owner";
/// The stack and stage that wrote an object, as `stack/stage`. Kubernetes
/// copies a Deployment's annotations onto its ReplicaSets, so what a
/// replaced Deployment left running can be told apart from another stack's.
pub(crate) const STACK: &str = "spelter.run/stack";
/// A single, public object with a stable name. There is deliberately no
/// constructor for Secret bodies. Use a secretKeyRef or a mounted volume.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Value")]
pub struct Manifest(pub(crate) Value);

pub(crate) fn dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// Kubernetes applies the same syntax to Secret and ConfigMap keys.
pub(crate) fn valid_data_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 253
        && key != "."
        && !key.starts_with("..")
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

impl TryFrom<Value> for Manifest {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        for pointer in ["/apiVersion", "/kind", "/metadata/name"] {
            if value
                .pointer(pointer)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                bail!("Kubernetes object needs {pointer}");
            }
        }
        let manifest = Self(value);
        let value = &manifest.0;
        if value["apiVersion"] == "v1" && manifest.kind() == "ConfigMap" {
            for field in ["data", "binaryData"] {
                if value[field].is_null() {
                    continue;
                }
                let Some(entries) = value[field].as_object() else {
                    bail!("ConfigMap {} needs an object at {field}", manifest.name());
                };
                for key in entries.keys() {
                    if !valid_data_key(key) {
                        bail!("ConfigMap {} has an invalid key {key:?}", manifest.name());
                    }
                    if field == "binaryData" && value["data"].get(key).is_some() {
                        bail!(
                            "ConfigMap {} repeats key {key:?} in data and binaryData",
                            manifest.name()
                        );
                    }
                }
            }
        }
        if manifest.kind().eq_ignore_ascii_case("Secret") || manifest.kind().ends_with("List") {
            bail!("declare individual public objects and refer to existing Secrets by name");
        }
        if manifest.kind().eq_ignore_ascii_case("Namespace")
            && matches!(
                manifest.name(),
                "default" | "kube-public" | "kube-system" | "kube-node-lease"
            )
        {
            bail!("use an existing namespace for reserved Kubernetes namespaces");
        }
        let metadata = &value["metadata"];
        for field in ["annotations", "labels"] {
            if let Some(map) = metadata.get(field).filter(|v| !v.is_null())
                && !map
                    .as_object()
                    .is_some_and(|values| values.values().all(Value::is_string))
            {
                bail!("metadata.{field} must be a map of string values");
            }
        }
        if manifest.version().starts_with('/') || manifest.version().matches('/').count() > 1 {
            bail!("invalid Kubernetes apiVersion");
        }
        for field in [
            "generateName",
            "uid",
            "resourceVersion",
            "managedFields",
            "deletionTimestamp",
            "generation",
        ] {
            if metadata.get(field).is_some_and(|field| !field.is_null()) {
                bail!("remove server metadata.{field} before declaring a Kubernetes object");
            }
        }
        if metadata["annotations"].get(OWNER).is_some()
            || metadata["annotations"].get(STACK).is_some()
            || metadata["annotations"]
                .get("kubectl.kubernetes.io/last-applied-configuration")
                .is_some()
        {
            bail!("remove ownership and last-applied annotations");
        }
        if metadata
            .get("namespace")
            .is_some_and(|ns| !ns.as_str().is_some_and(dns_label))
        {
            bail!("Kubernetes namespace must be a DNS label of 1–63 characters");
        }
        if !value["status"].is_null() {
            bail!("Kubernetes status is managed by the controller");
        }
        for part in [
            manifest.name(),
            manifest.namespace().unwrap_or("-"),
            manifest.kind(),
            manifest.group_version().1,
        ] {
            if !part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.'))
                || matches!(part, "" | "." | "..")
            {
                bail!("invalid Kubernetes name, version or kind");
            }
        }
        let group = manifest.group_version().0;
        if !group
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.'))
            || matches!(group, "." | "..")
        {
            bail!("invalid Kubernetes API group");
        }
        Ok(manifest)
    }
}

impl Manifest {
    /// Accept a native k8s-openapi type or the equivalent JSON value.
    pub fn new(object: impl Serialize) -> Result<Self> {
        serde_json::to_value(object)?.try_into()
    }

    pub fn as_json(&self) -> &Value {
        &self.0
    }
    pub fn name(&self) -> &str {
        self.0["metadata"]["name"].as_str().unwrap()
    }
    pub fn namespace(&self) -> Option<&str> {
        self.0["metadata"]["namespace"].as_str()
    }
    pub fn kind(&self) -> &str {
        self.0["kind"].as_str().unwrap()
    }
    pub fn version(&self) -> &str {
        self.0["apiVersion"].as_str().unwrap()
    }
    pub(crate) fn group_version(&self) -> (&str, &str) {
        self.version()
            .split_once('/')
            .unwrap_or(("", self.version()))
    }
    // Changing the API version of an object does not allocate another object.
    pub(crate) fn key(&self) -> String {
        let group = self.group_version().0;
        format!(
            "{}/{}/{}/{}",
            if group.is_empty() { "core" } else { group },
            self.kind(),
            self.namespace().unwrap_or("-"),
            self.name()
        )
    }
}

impl Manifest {
    /// Whether deleting the object loses what cannot be recreated: a
    /// claim's or a volume's data, a StatefulSet's claims, every custom
    /// resource of a definition, or everything in a namespace. An object
    /// that Helm would keep, marked `helm.sh/resource-policy: keep`, is
    /// kept too.
    pub(crate) fn holds_data(&self) -> bool {
        let keep = self.0["metadata"]["annotations"]["helm.sh/resource-policy"] == "keep";
        keep || matches!(
            (self.group_version().0, self.kind()),
            (
                "",
                "PersistentVolumeClaim" | "PersistentVolume" | "Namespace"
            ) | ("apps", "StatefulSet")
                | ("apiextensions.k8s.io", "CustomResourceDefinition")
        )
    }
}

/// One graph node for each object, including objects expanded from charts.
/// Dependencies are ordinary references and are never sent to the API.
///
/// An object whose deletion loses what cannot be recreated is retained
/// when it is removed, replaced or its stage is destroyed, unless the
/// program says otherwise on it with
/// [`destroy`](spelter::ResourceExt::destroy): a PersistentVolumeClaim, a
/// PersistentVolume, a StatefulSet, a CustomResourceDefinition, a
/// Namespace, and any object that Helm would keep.
#[derive(Clone, Debug)]
pub struct Object {
    declaration: Declaration,
    holds_data: bool,
}

/// The props of an [`Object`] as its provider reads them.
#[derive(Clone, Debug, Deserialize)]
pub struct ObjectProps {
    pub manifest: Manifest,
    #[serde(default)]
    pub after: Vec<String>,
    /// The CRD that this object depends on, when installed in one graph.
    #[serde(default)]
    pub definition: Option<String>,
}

/// What an [`Object`] is declared with: a [`Manifest`], whose kind says
/// whether the object holds data, or an [`Input`] built from other
/// resources' outputs, which is taken not to.
pub trait IntoManifest {
    #[doc(hidden)]
    fn into_manifest(self) -> (Input<Manifest>, bool);
}

impl IntoManifest for Manifest {
    fn into_manifest(self) -> (Input<Manifest>, bool) {
        let holds_data = self.holds_data();
        (self.into(), holds_data)
    }
}

impl IntoManifest for Input<Manifest> {
    fn into_manifest(self) -> (Input<Manifest>, bool) {
        (self, false)
    }
}

impl Object {
    /// Whether deleting it loses what cannot be recreated.
    pub(crate) fn holds_data(&self) -> bool {
        self.holds_data
    }

    /// Declare a `Kubernetes.Object` with this ID: its name within the stack.
    pub fn new(id: impl Into<String>, manifest: impl IntoManifest) -> Self {
        let (manifest, holds_data) = manifest.into_manifest();
        let mut declaration = Declaration::new(id);
        declaration.set::<Manifest>("manifest", manifest);
        Object {
            declaration,
            holds_data,
        }
    }

    /// Objects to create first and delete last, by an output of each.
    pub fn after<Item: Into<Input<String>>>(
        mut self,
        values: impl IntoIterator<Item = Item>,
    ) -> Self {
        self.declaration
            .set("after", Input::<Vec<String>>::list(values));
        self
    }

    /// The CRD that this object depends on, when installed in one graph.
    pub fn definition(mut self, value: impl Into<Input<String>>) -> Self {
        self.declaration.set::<String>("definition", value);
        self
    }
}

impl Resource for Object {
    const TYPE: &'static str = "Kubernetes.Object";
    const ORIGIN: &'static str = env!("CARGO_PKG_NAME");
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

    fn default_removal(&self) -> RemovalPolicy {
        if self.holds_data {
            RemovalPolicy::Retain
        } else {
            RemovalPolicy::Destroy
        }
    }
}

spelter::__listed!(Object);

#[spelter::attrs]
pub struct ObjectAttrs {
    pub name: String,
    pub uid: String,
    pub digest: String,
    pub ready: bool,
}

/// A resource that is one Kubernetes object, with the provider of
/// [`Object`]: an object, and a workload once it has its manifest. Not
/// nameable outside this crate, so only its own types have it.
#[doc(hidden)]
pub trait ObjectKind:
    Resource<Props = ObjectProps, Attrs = ObjectAttrs, Provider = Kubernetes>
{
}

impl ObjectKind for Object {}
