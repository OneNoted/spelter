use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};
#[cfg(not(spelter_function))]
use std::{io::Write, process::Command};

#[cfg(not(spelter_function))]
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
#[cfg(not(spelter_function))]
use spelter::{Error, ResultExt};
use spelter::{Handle, Output, ResourceExt, Result, bail};

use crate::{Manifest, Namespace, Object};

/// A collection of public objects, each with a separate lifecycle. Identity
/// comes from the object, independent of file order or a chart's version.
pub struct Bundle {
    id: String,
    objects: Vec<Value>,
    cluster: bool,
}

impl Bundle {
    /// The objects in one or more YAML documents. A pod's binary reads no
    /// YAML: the program only declares what the deployer installs.
    #[cfg(spelter_function)]
    pub fn yaml(id: impl Into<String>, yaml: &str) -> Result<Self> {
        let _ = yaml;
        Ok(Self {
            id: id.into(),
            objects: Vec::new(),
            cluster: false,
        })
    }

    /// The objects in one or more YAML documents.
    #[cfg(not(spelter_function))]
    pub fn yaml(id: impl Into<String>, yaml: &str) -> Result<Self> {
        let mut objects = vec![];
        for document in serde_yaml_ng::Deserializer::from_str(yaml) {
            let value = Value::deserialize(document)?;
            match value.get("kind").and_then(Value::as_str) {
                Some("List") => {
                    let items = value["items"]
                        .as_array()
                        .ok_or_else(|| Error::invalid("List is missing items"))?;
                    objects.extend_from_slice(items);
                }
                _ if !value.is_null() => objects.push(value),
                _ => {}
            }
        }
        Self::new(id, objects)
    }

    pub fn new(
        id: impl Into<String>,
        objects: impl IntoIterator<Item = impl Serialize>,
    ) -> Result<Self> {
        let objects = objects
            .into_iter()
            .map(|object| {
                let object = Manifest::new(object)?;
                if !object.as_json()["metadata"]["annotations"]["helm.sh/hook"].is_null() {
                    bail!("Helm hooks require an explicit Spelter Job");
                }
                Ok(object.as_json().clone())
            })
            .collect::<Result<Vec<_>>>()?;
        if objects.is_empty() {
            bail!("empty Kubernetes bundle");
        }
        Ok(Self {
            id: id.into(),
            objects,
            cluster: false,
        })
    }

    /// Permit CRDs and other cluster-wide resources. Deleting a CRD also
    /// deletes all its instances in other namespaces. This is opt-in.
    pub fn allow_cluster_objects(mut self) -> Self {
        self.cluster = true;
        self
    }

    pub fn objects(&self) -> &[Value] {
        &self.objects
    }
}

/// Helm renders client-side. Spelter tracks the resulting objects, never
/// treats a chart release as an opaque, all-or-nothing resource.
pub struct Chart {
    release: String,
    source: PathBuf,
    version: Option<String>,
    values: Value,
    cluster: bool,
}

impl Chart {
    /// Use a local chart directory or a packaged chart.
    pub fn local(release: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            release: release.into(),
            source: path.into(),
            version: None,
            values: Value::Null,
            cluster: false,
        }
    }

    /// Render a remote chart such as oci://… at an explicit version.
    pub fn versioned(
        release: impl Into<String>,
        chart: impl Into<PathBuf>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            version: Some(version.into()),
            ..Self::local(release, chart)
        }
    }
    /// Only public values. Refer to an existing Secret in the chart.
    pub fn values(mut self, values: Value) -> Self {
        self.values = values;
        self
    }
    pub fn allow_cluster_objects(mut self) -> Self {
        self.cluster = true;
        self
    }

    /// The chart's objects. A pod's binary runs no Helm: the program only
    /// declares what the deployer installs.
    #[cfg(spelter_function)]
    pub fn render(self, namespace: &str) -> Result<Bundle> {
        let _ = namespace;
        Bundle::yaml(self.release, "")
    }

    /// The chart's objects, from `helm template`.
    #[cfg(not(spelter_function))]
    pub fn render(self, namespace: &str) -> Result<Bundle> {
        if self.release.is_empty()
            || self.release.starts_with('-')
            || self.source.as_os_str().to_string_lossy().starts_with('-')
        {
            bail!("invalid Helm release or chart name");
        }
        let mut cmd = Command::new("helm");
        cmd.arg("template")
            .arg(&self.release)
            .arg(&self.source)
            .args([
                "--namespace",
                namespace,
                "--no-hooks",
                "--skip-tests",
                "--include-crds",
            ]);
        if let Some(version) = self.version {
            if version.is_empty() || version.contains(['*', '<', '>', '^', '~', ' ', ',', '|']) {
                bail!("use an exact Helm chart version");
            }
            cmd.arg("--version").arg(version);
        } else if !self.source.exists() {
            bail!("local Helm chart does not exist. Use Chart::versioned for remote charts");
        }
        let mut file = tempfile::NamedTempFile::new()?;
        if !self.values.is_null() {
            file.write_all(&serde_json::to_vec(&self.values)?)?;
            cmd.arg("--values").arg(file.path());
        }
        let result = cmd.output().context("running helm template")?;
        if !result.status.success() {
            bail!(
                "helm template failed for {} ({})",
                self.release,
                result.status
            );
        }
        let mut bundle = Bundle::yaml(self.release, std::str::from_utf8(&result.stdout)?)?;
        bundle.cluster = self.cluster;
        Ok(bundle)
    }
}

fn cluster_kind(kind: &str) -> bool {
    matches!(
        kind,
        "Namespace"
            | "CustomResourceDefinition"
            | "ClusterRole"
            | "ClusterRoleBinding"
            | "PersistentVolume"
            | "StorageClass"
            | "IngressClass"
            | "PriorityClass"
            | "RuntimeClass"
            | "APIService"
            | "ValidatingWebhookConfiguration"
            | "MutatingWebhookConfiguration"
    )
}

fn priority(kind: &str) -> u8 {
    match kind {
        "CustomResourceDefinition" => 0,
        "Role"
        | "ClusterRole"
        | "ServiceAccount"
        | "ConfigMap"
        | "Service"
        | "PersistentVolumeClaim" => 1,
        "RoleBinding" | "ClusterRoleBinding" => 2,
        _ => 3,
    }
}

impl Namespace {
    #[track_caller]
    pub fn chart(&self, chart: Chart) -> Result<Vec<Handle<Object>>> {
        self.install(chart.render(&self.name)?)
    }

    /// Install a bundle without imposing an ordering on unrelated objects
    /// in the same tier. References reverse the order for teardown.
    #[track_caller]
    pub fn install(&self, mut bundle: Bundle) -> Result<Vec<Handle<Object>>> {
        let scope = self.cx.scope(&bundle.id);
        bundle
            .objects
            .sort_by_key(|value| priority(value["kind"].as_str().unwrap()));
        let mut definitions = BTreeMap::new();
        let mut ids = BTreeSet::new();
        let mut handles = Vec::new();
        let mut previous: Vec<Output<String>> = Vec::new();
        let mut current = Vec::new();
        let mut tier = 0;
        for mut value in bundle.objects {
            let initial = Manifest::new(&value)?;
            let kind = initial.kind();
            if kind == "Namespace" {
                bail!("declare namespaces explicitly outside the chart");
            }
            if tier != priority(kind) {
                previous.append(&mut current);
                tier = priority(kind);
            }
            let group = initial.group_version().0;
            let definition = definitions
                .get(&(group.to_owned(), kind.to_owned()))
                .cloned();
            let cluster = match &definition {
                Some((_, is_cluster)) => *is_cluster,
                None => cluster_kind(kind),
            };
            let mut deps = previous.clone();
            if cluster {
                if !bundle.cluster {
                    bail!("{kind} needs allow_cluster_objects()");
                }
            } else {
                if initial.namespace().is_some_and(|ns| ns != self.name) {
                    bail!("{} targets a different namespace", initial.key());
                }
                value["metadata"]["namespace"] = Value::String(self.name.clone());
                if let Some(parent) = &self.parent {
                    deps.push(parent.name.clone());
                }
            }
            let manifest = Manifest::new(value)?;
            let key = manifest.key();
            if !ids.insert(key.clone()) {
                bail!("duplicate object {key}");
            }
            let id = format!(
                "{}-{}-{}",
                kind,
                manifest.name(),
                &crate::sha(key.as_bytes())[..10]
            );
            if kind == "CustomResourceDefinition" {
                let spec = &manifest.as_json()["spec"];
                let (Some(group), Some(kind)) =
                    (spec["group"].as_str(), spec["names"]["kind"].as_str())
                else {
                    bail!("a CRD must declare its group and kind");
                };
                definitions.insert(
                    (group.to_owned(), kind.to_owned()),
                    (manifest.name().to_owned(), spec["scope"] == "Cluster"),
                );
            }
            let mut declaration = Object::new(id, manifest).after(deps);
            if let Some((name, _)) = definition {
                declaration = declaration.definition(name);
            }
            if cluster {
                declaration = declaration.adopt_if(false);
            } else {
                declaration = self.declared(declaration);
            }
            let handle = scope.add(declaration);
            current.push(handle.name.clone());
            handles.push(handle);
        }
        Ok(handles)
    }
}
