use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use kube::{
    Api, ResourceExt,
    api::{DeleteParams, DynamicObject, Patch, PatchParams, PostParams, Preconditions},
    core::{Status, response::StatusCause},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spelter::{
    Apply, Delete, Error, Forecast, Found, Identity, Observe, Planning, Provider, Result, bail,
};
use tokio::time::{Instant, sleep};

use crate::Kubernetes;
use k8s_openapi::api::apps::v1::ReplicaSet;

pub(crate) const OWNER: &str = "spelter.run/owner";
/// The versions of the Secrets that a long-running pod template reads.
pub(crate) const SECRETS: &str = "spelter.run/secrets";
fn deployment(manifest: &Manifest) -> bool {
    manifest.group_version().0 == "apps" && manifest.kind() == "Deployment"
}

fn rolling_deployment(manifest: &Manifest) -> bool {
    deployment(manifest) && manifest.as_json()["spec"]["strategy"]["type"] != "Recreate"
}

/// Secrets read by a pod template whose containers keep running. Kubelet
/// resolves a Secret only when a container starts. A Job's new pods
/// already read the current value.
fn secret_names(manifest: &Manifest) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if manifest.group_version().0 != "apps"
        || !matches!(manifest.kind(), "Deployment" | "StatefulSet" | "DaemonSet")
    {
        return names;
    }
    let spec = &manifest.as_json()["spec"]["template"]["spec"];
    let mut add = |name: &Value| {
        if let Some(name) = name.as_str() {
            names.insert(name.to_owned());
        }
    };
    for field in ["initContainers", "containers"] {
        for container in spec[field].as_array().into_iter().flatten() {
            for var in container["env"].as_array().into_iter().flatten() {
                add(&var["valueFrom"]["secretKeyRef"]["name"]);
            }
            for source in container["envFrom"].as_array().into_iter().flatten() {
                add(&source["secretRef"]["name"]);
            }
        }
    }
    for volume in spec["volumes"].as_array().into_iter().flatten() {
        add(&volume["secret"]["secretName"]);
        for source in volume["projected"]["sources"]
            .as_array()
            .into_iter()
            .flatten()
        {
            add(&source["secret"]["name"]);
        }
    }
    names
}

/// A single, public object with a stable name. There is deliberately no
/// constructor for Secret bodies. Use a secretKeyRef or a mounted volume.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Value")]
pub struct Manifest(Value);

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

    fn desired(&self, owner: &str) -> Value {
        let mut desired = self.0.clone();
        desired["metadata"]["annotations"][OWNER] = json!(owner);
        desired
    }
}

/// One graph node for each object, including objects expanded from charts.
/// Dependencies are ordinary references and are never sent to the API.
#[spelter::resource("Kubernetes.Object", attrs = ObjectAttrs, provider = Kubernetes)]
pub struct Object {
    #[prop(required)]
    pub manifest: Manifest,
    pub after: Vec<String>,
    /// The CRD that this object depends on, when installed in one graph.
    pub definition: Option<String>,
}

#[spelter::attrs]
pub struct ObjectAttrs {
    pub name: String,
    pub uid: String,
    pub digest: String,
    pub ready: bool,
}

// Compare only the fields declared by this stack. Kubernetes defaults fields
// and controllers add list elements, labels, annotations and status.
fn project(shape: &Value, actual: &Value) -> Value {
    match (shape, actual) {
        (Value::Object(fields), Value::Object(_)) => fields
            .keys()
            .map(|name| (name.clone(), project(&shape[name], &actual[name])))
            .collect(),
        (Value::Array(fields), Value::Array(values))
            if !fields.is_empty() && fields.iter().all(|f| f["name"].is_string()) =>
        {
            fields
                .iter()
                .map(|field| {
                    let found = values.iter().find(|value| value["name"] == field["name"]);
                    project(field, found.unwrap_or(&Value::Null))
                })
                .collect()
        }
        (Value::Array(fields), Value::Array(values)) if fields.len() == values.len() => fields
            .iter()
            .zip(values)
            .map(|(field, value)| project(field, value))
            .collect(),
        _ => actual.clone(),
    }
}

// Server-side apply names each contested field and its manager. Spelter
// never forces, so say who holds the field and how to stop declaring it.
fn manager_conflict(manifest: &Manifest, status: &kube::core::Status) -> Option<Error> {
    let causes = status
        .details
        .as_ref()?
        .causes
        .iter()
        .filter(|cause| cause.reason == "FieldManagerConflict")
        .collect::<Vec<_>>();
    if causes.is_empty() {
        return None;
    }
    let fields = causes
        .iter()
        .map(|cause| {
            let holder = cause
                .message
                .strip_prefix("conflict with ")
                .unwrap_or(&cause.message);
            format!("{} is managed by {holder}", cause.field)
        })
        .collect::<Vec<_>>()
        .join("; ");
    let hint = if causes.iter().any(|c| c.field == ".spec.replicas") {
        "Declare the workload autoscaled() instead of setting replicas to leave the count to that manager"
    } else {
        "Stop declaring the field, or have that manager release it"
    };
    Some(Error::conflict(format!(
        "Kubernetes conflict on {}: {fields}. Spelter does not take fields from another manager. {hint}",
        manifest.key()
    )))
}

fn first_line(message: &str) -> &str {
    message.lines().next().unwrap_or_default()
}

/// The first condition of this type and status.
fn condition<'a>(status: &'a Value, kind: &str, truth: &str) -> Option<&'a Value> {
    status["conditions"]
        .as_array()?
        .iter()
        .find(|c| c["type"] == kind && c["status"] == truth)
}

/// Kubernetes sets some fields only at creation. Spelter recreates an object
/// to change one only where that is what a person would do and recreating
/// loses nothing. Each entry is the cause a Kubernetes 1.36 API server reports
/// for the refused update. Every other refused change is an error, in
/// particular on a PersistentVolumeClaim, PersistentVolume, StatefulSet,
/// Namespace, CustomResourceDefinition or custom resource, which can hold
/// data. Secret bodies never pass through Object (see Manifest), and a
/// generated key replaces itself.
fn recreatable(manifest: &Manifest, live: &Value, cause: &StatusCause) -> bool {
    let field = cause.field.as_str();
    match (
        manifest.group_version().0,
        manifest.kind(),
        cause.reason.as_str(),
    ) {
        // "spec.clusterIPs[0]: may not change once set". Clients find the
        // Service by its DNS name, which stays. Only for type ClusterIP: a
        // node port or a load balancer's address would be lost with it.
        ("", "Service", "FieldValueInvalid") => {
            live["spec"]["type"] == "ClusterIP"
                && (field == "spec.clusterIP" || field.starts_with("spec.clusterIPs["))
        }
        // "spec.selector: field is immutable". Its pods keep no state, and a
        // rolling Deployment's old pods serve until the new ones are ready.
        ("apps", "Deployment", "FieldValueInvalid") => field == "spec.selector",
        // "spec.template", or "spec.template.spec" while suspended. A changed
        // Job is a new run. Only once it has finished, never cutting one short.
        ("batch", "Job", "FieldValueInvalid") => {
            (field == "spec.template" || field.starts_with("spec.template."))
                && ["Complete", "Failed"]
                    .iter()
                    .any(|kind| condition(&live["status"], kind, "True").is_some())
        }
        // "data: field is immutable when `immutable` is set". The stack
        // declares every key, and nobody can have added one since.
        ("", "ConfigMap", "FieldValueForbidden") => {
            matches!(field, "data" | "binaryData" | "immutable")
        }
        // "roleRef: cannot change roleRef". A binding holds nothing, and
        // `kubectl auth reconcile` recreates one the same way.
        (
            "rbac.authorization.k8s.io",
            "RoleBinding" | "ClusterRoleBinding",
            "FieldValueInvalid",
        ) => field == "roleRef",
        _ => false,
    }
}

/// An update that Kubernetes refuses. If it would accept the same object
/// new, the refusal is about changing it in place.
async fn refused(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    owner: &str,
    status: &Status,
) -> Error {
    let params = PostParams {
        dry_run: true,
        field_manager: Some(format!("spelter-{owner}")),
    };
    let created = match serde_json::from_value(manifest.desired(owner)) {
        Ok(object) => api.create(&params, &object).await,
        Err(error) => return error.into(),
    };
    match created {
        // Validation and admission run before the name is checked.
        Err(kube::Error::Api(new)) if new.code == 409 => {}
        Err(error) => return classify(error),
        Ok(_) => {}
    }
    in_place(
        manifest,
        status,
        "Kubernetes takes that only in a new object, and Spelter recreates one only where \
         nothing it holds is lost. Declare a new object beside it, or delete it yourself if \
         what it holds can go, and deploy again",
    )
}

// Describe a refusal by object, field and kind of problem only. The API
// server's message, and an admission webhook's, can repeat the submitted
// value, which for a Job or Pod is the whole template with commands,
// arguments and plain environment values. Name the path the way
// differing_field does, never the value. Only the API server's own
// validation (422) states rules worth quoting.
fn describe(status: &Status) -> String {
    let details = status.details.as_ref();
    let subject = details
        .map(|d| [d.kind.as_str(), d.name.as_str()])
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut text = format!(
        "Kubernetes refused {} ({} {})",
        if subject.is_empty() {
            "the request"
        } else {
            &subject
        },
        status.code,
        status.reason
    );
    for (i, cause) in details.iter().flat_map(|d| &d.causes).enumerate() {
        let problem = match cause.reason.as_str() {
            "FieldValueRequired"
            | "FieldValueForbidden"
            | "FieldValueTooLong"
            | "FieldValueTooMany"
                if status.code == 422 =>
            {
                first_line(&cause.message)
            }
            "FieldValueRequired" => "required",
            "FieldValueForbidden" => "forbidden",
            "FieldValueTooLong" => "too long",
            "FieldValueTooMany" => "too many",
            "FieldValueInvalid" => "invalid value",
            "FieldValueNotSupported" => "unsupported value",
            "FieldValueDuplicate" => "duplicate value",
            "FieldValueNotFound" => "not found",
            "FieldValueTypeInvalid" => "invalid type",
            _ => "rejected",
        };
        text.push_str(if i == 0 { ": " } else { "; " });
        text.push_str(&format!("{}: {problem}", cause.field));
    }
    text
}

fn classify(error: kube::Error) -> Error {
    let kube::Error::Api(status) = &error else {
        return error.into();
    };
    let refused = describe(status);
    match status.code {
        409 => Error::conflict(format!("{refused}. Spelter does not force a write")),
        429 | 503 => Error::not_ready(format!("Kubernetes is busy ({})", status.code)),
        422 => Error::invalid(refused),
        403 => Error::msg(format!(
            "{refused}. Check what this identity may do and the cluster's admission webhooks"
        )),
        _ => Error::msg(refused),
    }
}

fn in_place(manifest: &Manifest, status: &Status, advice: &str) -> Error {
    let fields = status
        .details
        .iter()
        .flat_map(|details| &details.causes)
        .map(|cause| cause.field.as_str())
        .collect::<Vec<_>>();
    Error::conflict(format!(
        "{} cannot change {} in place. {advice}",
        manifest.key(),
        fields.join(", ")
    ))
}

fn readiness(manifest: &Manifest, object: &DynamicObject) -> Result<bool> {
    let status = &object.data["status"];
    let condition = |kind: &str, truth: &str| condition(status, kind, truth);
    let observed = || {
        status["observedGeneration"].as_i64().unwrap_or_default()
            >= object.metadata.generation.unwrap_or_default()
    };
    let replicas = || object.data["spec"]["replicas"].as_u64().unwrap_or(1);
    let count = |field: &str| status[field].as_u64().unwrap_or(0);
    let ready = match (manifest.group_version().0, manifest.kind()) {
        ("apps", "Deployment") => {
            if !observed() {
                return Ok(false);
            }
            if let Some(failed) = condition("Progressing", "False")
                && failed["reason"] == "ProgressDeadlineExceeded"
            {
                bail!(
                    "rollout of {} exceeded its progress deadline",
                    manifest.key()
                );
            }
            [
                "updatedReplicas",
                "replicas",
                "availableReplicas",
                "readyReplicas",
            ]
            .iter()
            .all(|field| count(field) == replicas())
        }
        ("apps", "StatefulSet") => {
            observed()
                && count("readyReplicas") == replicas()
                && count("updatedReplicas") == replicas()
        }
        ("apps", "DaemonSet") => {
            observed()
                && ["numberReady", "numberAvailable", "updatedNumberScheduled"]
                    .iter()
                    .all(|field| count(field) == count("desiredNumberScheduled"))
        }
        ("batch", "Job") => {
            if let Some(failed) = condition("Failed", "True") {
                bail!("Job {} failed ({})", manifest.name(), failed["reason"]);
            }
            condition("Complete", "True").is_some() || condition("Suspended", "True").is_some()
        }
        ("apiextensions.k8s.io", "CustomResourceDefinition") => {
            condition("Established", "True").is_some()
        }
        ("", "Namespace") => status["phase"] == "Active",
        ("", "Pod") if status["phase"] == "Failed" => bail!("Pod {} failed", manifest.name()),
        ("", "Pod") => condition("Ready", "True").is_some() || status["phase"] == "Succeeded",
        _ => true,
    };
    Ok(ready)
}

fn owned(object: &DynamicObject, owner: &str, attrs: Option<&ObjectAttrs>) -> bool {
    object.annotations().get(OWNER).is_some_and(|o| o == owner)
        && attrs.is_none_or(|a| object.metadata.uid.as_deref() == Some(&a.uid))
}

// Report the path in the admission projection without disclosing a
// substituted command argument, environment value or credential reference.
fn differing_field(before: &Value, after: &Value) -> String {
    match (before, after) {
        (Value::Object(a), Value::Object(b)) => {
            if let Some(key) = a
                .keys()
                .chain(b.keys())
                .find(|key| a.get(*key) != b.get(*key))
            {
                return format!(".{key}{}", differing_field(&before[key], &after[key]));
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            let i = a.iter().zip(b).take_while(|(a, b)| a == b).count();
            return format!("[{i}]{}", differing_field(&before[i], &after[i]));
        }
        _ => {}
    }
    String::new()
}

fn check_admission(manifest: &Manifest, live: &Value) -> Result<()> {
    use crate::inspect::admission_fields;
    let declared = admission_fields(manifest.as_json());
    let admitted = admission_fields(live);
    if declared != admitted {
        let field = match (&declared, &admitted) {
            (Some(before), Some(after)) => differing_field(before, after),
            _ => String::new(),
        };
        return Err(Error::conflict(format!(
            "{}{field} has an undeclared change after admission. Check the owning controller or policy",
            manifest.key()
        )));
    }
    Ok(())
}

fn attributes(
    manifest: &Manifest,
    object: &DynamicObject,
    secrets: Option<&str>,
) -> Result<ObjectAttrs> {
    let live = serde_json::to_value(object)?;
    let data = project(&manifest.0, &live);
    let rolled = live["spec"]["template"]["metadata"]["annotations"][SECRETS].as_str();
    // Keep ownership observable so an operator can still remove the object.
    // A changed control must participate even if all declared fields match.
    let digest = if check_admission(manifest, &live).is_err() {
        crate::sha(&serde_json::to_vec(&(
            "admission changed",
            data,
            crate::inspect::admission_fields(&live),
        ))?)
    } else if secrets.is_some() && secrets != rolled {
        // A Secret changed after the pods started. Plan another rollout.
        crate::sha(&serde_json::to_vec(&("secrets changed", data))?)
    } else {
        crate::sha(&serde_json::to_vec(&data)?)
    };
    Ok(ObjectAttrs {
        name: manifest.name().into(),
        uid: object
            .metadata
            .uid
            .clone()
            .ok_or_else(|| Error::invalid("Kubernetes did not return a UID"))?,
        digest,
        // A failed rollout must still be observable and deletable.
        ready: readiness(manifest, object).unwrap_or(false),
    })
}

/// Create or update the object. An update that Kubernetes refuses as
/// invalid returns the refusal, so planning can decide what to do.
async fn submit(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    owner: &str,
    current: Option<&DynamicObject>,
    dry_run: bool,
    secrets: Option<&str>,
) -> Result<std::result::Result<DynamicObject, Box<Status>>> {
    let manager = format!("spelter-{owner}");
    let mut desired = manifest.desired(owner);
    if let Some(secrets) = secrets {
        desired["spec"]["template"]["metadata"]["annotations"][SECRETS] = json!(secrets);
    }
    let object = if let Some(current) = current {
        if current.metadata.deletion_timestamp.is_some() {
            return Err(Error::not_ready(format!(
                "{} is terminating",
                manifest.key()
            )));
        }
        // Never take a field from another manager. The resourceVersion
        // turns a race between our ownership check and the PATCH into 409.
        desired["metadata"]["resourceVersion"] = json!(
            current
                .metadata
                .resource_version
                .as_ref()
                .ok_or_else(|| Error::invalid("missing resourceVersion"))?
        );
        desired["metadata"]["uid"] = json!(
            current
                .metadata
                .uid
                .as_ref()
                .ok_or_else(|| Error::invalid("missing UID"))?
        );
        let mut params = PatchParams::apply(&manager).validation_strict();
        params.dry_run = dry_run;
        match api
            .patch(manifest.name(), &params, &Patch::Apply(desired))
            .await
        {
            Err(kube::Error::Api(status)) => {
                if let Some(conflict) = manager_conflict(manifest, &status) {
                    return Err(conflict);
                }
                if status.code == 422 {
                    return Ok(Err(status));
                }
                Err(classify(kube::Error::Api(status)))
            }
            result => result.map_err(classify),
        }
    } else {
        // POST rather than an upsert. If someone occupied the target after
        // GET, creation must fail without modifying their object.
        let params = PostParams {
            dry_run,
            field_manager: Some(manager),
        };
        let resource = serde_json::from_value(desired)?;
        api.create(&params, &resource).await.map_err(classify)
    }?;
    check_admission(manifest, &serde_json::to_value(&object)?)?;
    Ok(Ok(object))
}

/// Validate a replacement while an earlier generation still holds the name.
/// A server-generated name lets the API server and admission check the whole
/// object as a create. Nothing is stored.
async fn validate_fresh(api: &Api<DynamicObject>, manifest: &Manifest, owner: &str) -> Result<()> {
    let mut desired = manifest.desired(owner);
    let metadata = desired["metadata"].as_object_mut().unwrap();
    metadata.remove("name");
    metadata.insert(
        "generateName".into(),
        json!(format!("{}-", manifest.name())),
    );
    let params = PostParams {
        dry_run: true,
        field_manager: Some(format!("spelter-{owner}")),
    };
    let object = api
        .create(&params, &serde_json::from_value(desired)?)
        .await
        .map_err(classify)?;
    check_admission(manifest, &serde_json::to_value(&object)?)
}

// Kubernetes considers POST (Update) and SSA (Apply) separate managers,
// even with identical names. Transfer just *our* POST entry, atomically,
// while it still belongs to the exact revision returned by the server.
// A lost acknowledgement is safe. Every retry inspects the live entry.
async fn finish_create(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    owner: &str,
    mut object: DynamicObject,
) -> Result<DynamicObject> {
    let manager = format!("spelter-{owner}");
    let uid = object.metadata.uid.clone();
    for _ in 0..8 {
        if object.metadata.uid != uid || !owned(&object, owner, None) {
            return Err(Error::conflict(format!(
                "{} changed ownership during creation",
                manifest.key()
            )));
        }
        let fields = object
            .metadata
            .managed_fields
            .as_deref()
            .unwrap_or_default();
        let ours = |entry: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ManagedFieldsEntry,
                    operation: &str| {
            entry.manager.as_ref() == Some(&manager)
                && entry.operation.as_deref() == Some(operation)
        };
        let Some(index) = fields.iter().position(|f| ours(f, "Update")) else {
            return Ok(object);
        };
        let path = format!("/metadata/managedFields/{index}");
        // A scale entry only records the pod count a replacement kept from
        // its predecessor, which the stack must not own.
        let change = if fields[index]
            .subresource
            .as_deref()
            .is_some_and(|s| !s.is_empty())
            || fields.iter().any(|f| ours(f, "Apply"))
        {
            json!({"op":"remove","path":path})
        } else {
            json!({"op":"replace","path":format!("{path}/operation"),"value":"Apply"})
        };
        let operations = json!([
            {"op":"test","path":"/metadata/uid","value":object.metadata.uid},
            {"op":"test","path":"/metadata/resourceVersion","value":object.metadata.resource_version},
            {"op":"test","path":format!("{path}/manager"),"value":manager},
            {"op":"test","path":format!("{path}/operation"),"value":"Update"},
            change,
        ]);
        match api
            .patch(
                manifest.name(),
                &PatchParams::default(),
                &Patch::<Value>::Json(serde_json::from_value(operations)?),
            )
            .await
        {
            Ok(updated) => object = updated,
            // Controllers can write status immediately, particularly on CRDs.
            // Retry only when a read confirms the revision really did advance.
            Err(kube::Error::Api(status)) if matches!(status.code, 409 | 422) => {
                let fresh = api.get(manifest.name()).await.map_err(classify)?;
                if fresh.metadata.resource_version == object.metadata.resource_version {
                    return Err(classify(kube::Error::Api(status)));
                }
                object = fresh;
            }
            Err(error) => return Err(classify(error)),
        }
    }
    Err(Error::conflict(format!(
        "{} kept changing during creation",
        manifest.key()
    )))
}

fn without_status(mut object: DynamicObject) -> DynamicObject {
    object.metadata.resource_version = None;
    if let Some(fields) = &mut object.metadata.managed_fields {
        fields.retain(|entry| entry.subresource.as_deref() != Some("status"));
        if fields.is_empty() {
            object.metadata.managed_fields = None;
        }
    }
    if let Some(data) = object.data.as_object_mut() {
        data.remove("status");
    }
    object
}

/// Delete exactly this revision. Orphaning leaves a Deployment's
/// ReplicaSets and pods running for its successor to retire.
async fn delete_revision(
    api: &Api<DynamicObject>,
    object: &DynamicObject,
    orphan: bool,
) -> Result<()> {
    let uid = object.uid().ok_or_else(|| Error::invalid("missing UID"))?;
    let name = object.name_any();
    let mut revision = object.resource_version();
    for _ in 0..8 {
        let version = revision.ok_or_else(|| Error::invalid("missing resourceVersion"))?;
        let params = DeleteParams {
            preconditions: Some(Preconditions {
                resource_version: Some(version.clone()),
                uid: Some(uid.clone()),
            }),
            ..if orphan {
                DeleteParams::orphan()
            } else {
                DeleteParams::foreground()
            }
        };
        match api.delete(&name, &params).await {
            Ok(_) => return Ok(()),
            Err(kube::Error::Api(status)) if status.code == 404 => return Ok(()),
            Err(kube::Error::Api(status)) if status.code == 409 => {
                // Controllers can report status between GET and DELETE.
                // Pin each attempt to a revision of the same reviewed object.
                let Some(fresh) = api.get_opt(&name).await.map_err(classify)? else {
                    return Ok(());
                };
                revision = fresh.resource_version();
                if revision.as_ref() == Some(&version)
                    || without_status(fresh) != without_status(object.clone())
                {
                    return Err(classify(kube::Error::Api(status)));
                }
            }
            Err(error) => return Err(classify(error)),
        }
    }
    Err(Error::conflict(format!(
        "{name} kept changing during deletion"
    )))
}

/// Restart counts of a Deployment's current containers, by pod UID and
/// container name, taken before a write. Only later restarts count, and
/// a new revision's pods start from zero.
type Restarts = BTreeMap<(String, String), i32>;

impl Kubernetes {
    /// Whether the workload's own Service still routes to these pods. On
    /// removal Spelter deletes the Service first, so a Service that still
    /// selects them means the Deployment is being replaced.
    async fn serving(&self, manifest: &Manifest) -> Result<bool> {
        let Some(namespace) = manifest.namespace() else {
            return Ok(false);
        };
        let api = Api::<k8s_openapi::api::core::v1::Service>::namespaced(
            self.session().await?.client.clone(),
            namespace,
        );
        let Some(service) = api.get_opt(manifest.name()).await.map_err(classify)? else {
            return Ok(false);
        };
        let labels = &manifest.as_json()["spec"]["template"]["metadata"]["labels"];
        let selector = service
            .spec
            .and_then(|spec| spec.selector)
            .unwrap_or_default();
        Ok(!selector.is_empty() && selector.iter().all(|(key, value)| labels[key] == **value))
    }

    // A Deployment's selector is fixed, so changing it replaces the
    // Deployment, deleting the old one first. The old pods then:
    //
    //   old        new        new ready            new never ready
    //   rolling*   rolling    serve until then     keep serving, deploy fails
    //   rolling*   recreate   stop before it starts; nothing serves if it fails
    //   rolling    any        stop with the old Deployment, before the new starts
    //   recreate   any        stop with the old Deployment, before the new starts
    //
    // * while the old Deployment's own Service still selects its pods. It is
    // then deleted without its ReplicaSets, which keep running without a
    // controller (`left_behind`). Every apply of a Deployment of that name
    // releases them, whatever its strategy, so a deploy stopped at any point
    // converges on the next. Deleting it, for example on removal after its
    // Service has gone, releases them too. A new Deployment that leaves its
    // count to kubectl or an autoscaler starts with as many pods as they ran.

    /// The ReplicaSets that a deleted Deployment of this name left running:
    /// no controller, the owner annotation that the Deployment controller
    /// copied from Spelter's Deployment, and the name it gives them.
    async fn left_behind(&self, manifest: &Manifest) -> Result<(Api<ReplicaSet>, Vec<ReplicaSet>)> {
        let namespace = manifest.namespace().unwrap_or("default");
        let api = Api::<ReplicaSet>::namespaced(self.session().await?.client.clone(), namespace);
        let name = manifest.name();
        let sets = api.list(&Default::default()).await.map_err(classify)?;
        let sets = sets
            .items
            .into_iter()
            .filter(|set| {
                let meta = &set.metadata;
                let hash = meta
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get("pod-template-hash"));
                crate::logs::controller(meta).is_none()
                    && meta
                        .annotations
                        .as_ref()
                        .is_some_and(|a| a.contains_key(OWNER))
                    && hash.is_some_and(|hash| {
                        let kept = name.len().min(252 - hash.len());
                        meta.name.as_deref() == Some(&format!("{}-{hash}", &name[..kept]))
                    })
            })
            .collect();
        Ok((api, sets))
    }

    /// Delete these ReplicaSets and their pods, and with `wait`, wait until
    /// the pods have stopped.
    async fn release(
        &self,
        manifest: &Manifest,
        (api, sets): &(Api<ReplicaSet>, Vec<ReplicaSet>),
        wait: bool,
    ) -> Result<()> {
        let uids = sets
            .iter()
            .filter_map(|set| set.metadata.uid.clone())
            .collect::<Vec<_>>();
        for (set, uid) in sets.iter().zip(&uids) {
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    uid: Some(uid.clone()),
                    resource_version: None,
                }),
                ..DeleteParams::foreground()
            };
            match api.delete(&set.name_any(), &params).await {
                Err(kube::Error::Api(status)) if status.code == 404 => {}
                result => {
                    result.map_err(classify)?;
                }
            }
        }
        let start = Instant::now();
        while wait
            && api
                .list_metadata(&Default::default())
                .await
                .map_err(classify)?
                .items
                .iter()
                .any(|set| {
                    set.metadata
                        .uid
                        .as_ref()
                        .is_some_and(|uid| uids.contains(uid))
                })
        {
            if start.elapsed() >= self.timeout {
                bail!("the old pods of {} are still stopping", manifest.key());
            }
            sleep(Duration::from_millis(300)).await;
        }
        Ok(())
    }

    /// The current version of each Secret that a long-running pod template
    /// reads, as one digest. A new version must change the template to reach
    /// running pods. Only names, UIDs and resourceVersions enter the digest,
    /// never anything derived from a Secret's data.
    async fn secret_versions(&self, manifest: &Manifest) -> Result<Option<String>> {
        let names = secret_names(manifest);
        let Some(namespace) = manifest.namespace().filter(|_| !names.is_empty()) else {
            return Ok(None);
        };
        let api = Api::<k8s_openapi::api::core::v1::Secret>::namespaced(
            self.session().await?.client.clone(),
            namespace,
        );
        let mut versions = BTreeMap::new();
        for name in names {
            let found = api.get_metadata_opt(&name).await.map_err(|error| {
                classify(error).context(format!(
                    "reading the version of Secret {name}, which {} reads",
                    manifest.key()
                ))
            })?;
            let version = found.map(|meta| (meta.metadata.uid, meta.metadata.resource_version));
            versions.insert(name, version);
        }
        Ok(Some(crate::sha(&serde_json::to_vec(&versions)?)))
    }

    /// The pods of a Deployment's current revision that are not being removed.
    async fn revision_pods(
        &self,
        manifest: &Manifest,
        deployment: &DynamicObject,
    ) -> Result<
        Option<(
            Api<k8s_openapi::api::core::v1::Pod>,
            Vec<k8s_openapi::api::core::v1::Pod>,
        )>,
    > {
        use k8s_openapi::api::{apps::v1::ReplicaSet, core::v1::Pod};
        use kube::api::ListParams;
        const REVISION: &str = "deployment.kubernetes.io/revision";
        let (Some(namespace), Some(revision), Some(uid)) = (
            manifest.namespace(),
            deployment.annotations().get(REVISION),
            &deployment.metadata.uid,
        ) else {
            return Ok(None);
        };
        let Some(labels) = deployment.data["spec"]["selector"]["matchLabels"].as_object() else {
            return Ok(None);
        };
        let selector = labels
            .iter()
            .filter_map(|(key, value)| Some(format!("{key}={}", value.as_str()?)))
            .collect::<Vec<_>>()
            .join(",");
        let controlled = |meta: &kube::core::ObjectMeta, owner: &str| {
            meta.owner_references
                .iter()
                .flatten()
                .any(|r| r.controller == Some(true) && r.uid == owner)
        };
        let client = self.session().await?.client.clone();
        let list = ListParams::default().labels(&selector);
        let sets = Api::<ReplicaSet>::namespaced(client.clone(), namespace)
            .list_metadata(&list)
            .await
            .map_err(classify)?;
        let Some(current) = sets
            .items
            .iter()
            .find(|set| {
                controlled(&set.metadata, uid)
                    && set
                        .metadata
                        .annotations
                        .as_ref()
                        .and_then(|a| a.get(REVISION))
                        == Some(revision)
            })
            .and_then(|set| set.metadata.uid.clone())
        else {
            return Ok(None);
        };
        let api = Api::<Pod>::namespaced(client, namespace);
        let pods = api
            .list(&list)
            .await
            .map_err(classify)?
            .items
            .into_iter()
            // A pod being removed, for example by a scale-down, stops on purpose.
            .filter(|pod| {
                controlled(&pod.metadata, &current) && pod.metadata.deletion_timestamp.is_none()
            })
            .collect();
        Ok(Some((api, pods)))
    }

    /// Restart counts before a write to this Deployment.
    async fn restarts(
        &self,
        manifest: &Manifest,
        current: Option<&DynamicObject>,
    ) -> Result<Restarts> {
        let mut counts = Restarts::new();
        let Some(current) = current else {
            return Ok(counts);
        };
        for pod in self
            .revision_pods(manifest, current)
            .await?
            .map(|(_, pods)| pods)
            .unwrap_or_default()
        {
            let uid = pod.metadata.uid.unwrap_or_default();
            for status in pod
                .status
                .and_then(|s| s.container_statuses)
                .into_iter()
                .flatten()
            {
                counts.insert((uid.clone(), status.name), status.restart_count);
            }
        }
        Ok(counts)
    }

    /// A container that exits during a rollout does not become healthy by
    /// waiting for the progress deadline. Report its exit and last output.
    async fn check_containers(
        &self,
        manifest: &Manifest,
        deployment: &DynamicObject,
        baseline: &Restarts,
    ) -> Result<()> {
        use kube::api::LogParams;
        let Some((pods, current)) = self.revision_pods(manifest, deployment).await? else {
            return Ok(());
        };
        for pod in current {
            let (Some(name), Some(pod_uid)) = (&pod.metadata.name, &pod.metadata.uid) else {
                continue;
            };
            let statuses = pod.status.and_then(|s| s.container_statuses);
            for status in statuses.into_iter().flatten() {
                let key = (pod_uid.clone(), status.name.clone());
                let before = baseline.get(&key).copied().unwrap_or(0);
                let now = status.state.as_ref().and_then(|s| s.terminated.as_ref());
                let last = status
                    .last_state
                    .as_ref()
                    .and_then(|s| s.terminated.as_ref());
                let exited = match (now, last) {
                    (Some(now), _) if now.exit_code != 0 => now,
                    (_, Some(last)) if status.restart_count > before => last,
                    _ => continue,
                };
                // After a restart, the failed run's output is the previous log.
                let params = LogParams {
                    container: Some(status.name.clone()),
                    previous: now.is_none(),
                    tail_lines: Some(10),
                    limit_bytes: Some(4096),
                    ..Default::default()
                };
                let output = pods.logs(name, &params).await.unwrap_or_default();
                let output = output
                    .lines()
                    .map(|line| format!("\n  | {line}"))
                    .collect::<String>();
                bail!(
                    "{}: container {} in pod {name} stopped with exit code {}{} during the rollout. Last log lines:{}",
                    manifest.key(),
                    status.name,
                    exited.exit_code,
                    exited
                        .reason
                        .as_deref()
                        .map(|r| format!(" ({r})"))
                        .unwrap_or_default(),
                    if output.is_empty() {
                        " none".into()
                    } else {
                        output
                    },
                );
            }
        }
        Ok(())
    }

    async fn wait_ready(
        &self,
        api: &Api<DynamicObject>,
        manifest: &Manifest,
        mut object: DynamicObject,
        owner: &str,
        secrets: Option<&str>,
        restarts: Option<&Restarts>,
    ) -> Result<ObjectAttrs> {
        let start = Instant::now();
        let uid = object.metadata.uid.clone();
        loop {
            if object.metadata.uid != uid
                || !owned(&object, owner, None)
                || object.metadata.deletion_timestamp.is_some()
            {
                return Err(Error::conflict(format!(
                    "{} changed owner during rollout",
                    manifest.key()
                )));
            }
            let ready = readiness(manifest, &object);
            if let Some(restarts) = restarts {
                self.check_containers(manifest, &object, restarts).await?;
            }
            if ready? {
                check_admission(manifest, &serde_json::to_value(&object)?)?;
                return attributes(manifest, &object, secrets);
            }
            if start.elapsed() >= self.timeout {
                bail!(
                    "{} did not become ready in {:?}. Check pod events and logs",
                    manifest.key(),
                    self.timeout
                );
            }
            sleep(Duration::from_millis(500)).await;
            object = api.get(manifest.name()).await.map_err(classify)?;
        }
    }
}

impl Provider<Object> for Kubernetes {
    fn logs(
        &self,
        target: Observe<'_, Object>,
        query: spelter::LogQuery,
    ) -> Result<Option<spelter::LogStream>> {
        crate::logs::source(self, target, query)
    }

    fn describe(&self, request: &spelter::Inspection<'_>) -> spelter::Description {
        crate::inspect::object(request)
    }

    fn observation(&self) -> spelter::Observation {
        spelter::Observation::Always
    }

    async fn destination(&self) -> Result<Option<String>> {
        Ok(Some(self.session().await?.destination.clone()))
    }

    fn physical_key(&self, _: Identity<'_>, props: &ObjectProps) -> Result<String> {
        Ok(props.manifest.key())
    }

    async fn observe(&self, req: Observe<'_, Object>) -> Result<Option<Found<ObjectAttrs>>> {
        let manifest = &req.props.manifest;
        if !self.definition_present(req.props).await? {
            return Ok(None);
        }
        let api = self.api(manifest).await?;
        let Some(object) = api.get_opt(manifest.name()).await.map_err(classify)? else {
            return Ok(None);
        };
        let secrets = self.secret_versions(manifest).await?;
        let attrs = attributes(manifest, &object, secrets.as_deref())?;
        Ok(Some(if owned(&object, req.identity.instance, req.attrs) {
            Found::Owned(attrs)
        } else {
            Found::Unowned(attrs)
        }))
    }

    async fn plan(&self, req: Planning<'_, Object>) -> Result<Forecast<Object>> {
        let Some(props) = req.props else {
            return Ok(req.forecast());
        };
        let manifest = &props.manifest;
        let name = manifest.name().to_owned();
        if req
            .prior
            .is_some_and(|prior| prior.props.manifest.key() != manifest.key())
        {
            return Ok(Forecast::<Object>::replace().know(|out| &out.name, &name));
        }
        if !self.definition_present(props).await? {
            return Ok(req.forecast().know(|out| &out.name, &name));
        }
        let api = self.api(manifest).await?;
        let current = api.get_opt(&name).await.map_err(classify)?;
        if let (Some(prior), Some(current)) = (req.prior, &current)
            && !owned(current, req.identity.instance, Some(prior.attrs))
        {
            return Err(Error::conflict(format!(
                "{} changed ownership or UID",
                manifest.key()
            )));
        }
        // A planned namespace is not created by dry-run. Defer validation
        // only for its children, then repeat when planning under the lock.
        let waiting_for_ns = current.is_none()
            && manifest
                .namespace()
                .is_some_and(|ns| props.after.iter().any(|dep| dep == ns));
        // The generation being replaced keeps the name until it is deleted
        // first. Any other owner was refused by the engine or by apply.
        let replacing = req.prior.is_none()
            && current.as_ref().is_some_and(|object| {
                object
                    .annotations()
                    .get(OWNER)
                    .is_some_and(|owner| owner != req.identity.instance)
            });
        if replacing {
            validate_fresh(&api, manifest, req.identity.instance).await?;
        } else if !waiting_for_ns || self.namespace_exists(manifest.namespace().unwrap()).await? {
            let secrets = self.secret_versions(manifest).await?;
            let submitted = submit(
                &api,
                manifest,
                req.identity.instance,
                current.as_ref(),
                true,
                secrets.as_deref(),
            )
            .await?;
            if let Err(status) = submitted {
                let live = serde_json::to_value(&current)?;
                let causes = status.details.iter().flat_map(|d| &d.causes);
                if req.prior.is_some()
                    && causes.clone().next().is_some()
                    && causes
                        .into_iter()
                        .all(|cause| recreatable(manifest, &live, cause))
                {
                    // The plan's changed props name the fields. The same name
                    // cannot exist twice, so the old object goes first.
                    return Ok(
                        Forecast::<Object>::replace_delete_first().know(|out| &out.name, &name)
                    );
                }
                return Err(refused(&api, manifest, req.identity.instance, &status).await);
            }
        }
        Ok(req.forecast().know(|out| &out.name, &name))
    }

    async fn apply(&self, req: Apply<'_, Object>) -> Result<ObjectAttrs> {
        let manifest = &req.props.manifest;
        let api = self.api(manifest).await?;
        let current = api.get_opt(manifest.name()).await.map_err(classify)?;
        if req.prior.is_some() && current.is_none() {
            return Err(Error::conflict(format!(
                "{} disappeared during an update. Plan again",
                manifest.key()
            )));
        }
        if let Some(object) = &current {
            let adopting = req.adopting
                && manifest.kind() != "Namespace"
                && !object.annotations().contains_key(OWNER)
                && req
                    .attrs
                    .is_some_and(|attrs| object.metadata.uid.as_deref() == Some(&attrs.uid));
            if !adopting && !owned(object, req.identity.instance, req.attrs) {
                return Err(Error::conflict(format!(
                    "{} changed ownership or UID",
                    manifest.key()
                )));
            }
        }
        let (restarts, left) = if deployment(manifest) {
            (
                Some(self.restarts(manifest, current.as_ref()).await?),
                Some(self.left_behind(manifest).await?),
            )
        } else {
            (None, None)
        };
        let rolling = rolling_deployment(manifest);
        // A planned namespace or CRD may not have existed during review.
        // Re-run admission against the exact object version about to change.
        let secrets = self.secret_versions(manifest).await?;
        let secrets = secrets.as_deref();
        submit(
            &api,
            manifest,
            req.identity.instance,
            current.as_ref(),
            true,
            secrets,
        )
        .await?
        .map_err(|status| in_place(manifest, &status, "Plan again"))?;
        if let Some(left) = &left
            && !rolling
        {
            // recreate(): the old pods stop before the new ones start.
            self.release(manifest, left, true).await?;
        }
        let mut object = submit(
            &api,
            manifest,
            req.identity.instance,
            current.as_ref(),
            false,
            secrets,
        )
        .await?
        .map_err(|status| in_place(manifest, &status, "Plan again"))?;
        let count = left.iter().flat_map(|(_, sets)| sets);
        let count: i32 = count.filter_map(|set| set.spec.as_ref()?.replicas).sum();
        if current.is_none() && count > 1 && manifest.as_json()["spec"]["replicas"].is_null() {
            // Through the scale subresource, so that the stack does not own
            // the count. finish_create removes the entry this writes.
            let params = PatchParams {
                field_manager: Some(format!("spelter-{}", req.identity.instance)),
                ..Default::default()
            };
            let scale = Patch::Merge(json!({"spec":{"replicas":count}}));
            api.patch_scale(manifest.name(), &params, &scale)
                .await
                .map_err(classify)?;
            object = api.get(manifest.name()).await.map_err(classify)?;
        }
        let object = finish_create(&api, manifest, req.identity.instance, object).await?;
        let attrs = self
            .wait_ready(
                &api,
                manifest,
                object,
                req.identity.instance,
                secrets,
                restarts.as_ref(),
            )
            .await?;
        if rolling && left.is_some() {
            // Listed again: the new Deployment may have adopted some.
            self.release(manifest, &self.left_behind(manifest).await?, false)
                .await?;
        }
        Ok(attrs)
    }

    async fn delete(&self, req: Delete<'_, Object>) -> Result<()> {
        if !self.definition_present(req.props).await? {
            return Ok(());
        }
        let manifest = &req.props.manifest;
        let api = self.api(manifest).await?;
        // Replacing a rolling Deployment, for example to change its selector,
        // must not take its Service down. Its pods keep serving until the
        // replacement is available. A Recreate Deployment stops first.
        let handover = rolling_deployment(manifest) && self.serving(manifest).await?;
        if let Some(object) = api.get_opt(manifest.name()).await.map_err(classify)? {
            if !owned(&object, req.identity.instance, req.attrs) {
                return Err(Error::conflict(format!(
                    "refusing to delete {} after an ownership or UID change",
                    manifest.key()
                )));
            }
            if object.metadata.deletion_timestamp.is_none() {
                delete_revision(&api, &object, handover).await?;
            }
            let start = Instant::now();
            while let Some(remaining) = api.get_opt(manifest.name()).await.map_err(classify)? {
                if remaining.metadata.uid != object.metadata.uid {
                    break;
                }
                if start.elapsed() >= self.timeout {
                    bail!("{} is still terminating. Check finalizers", manifest.key());
                }
                sleep(Duration::from_millis(300)).await;
            }
        }
        if deployment(manifest) && !handover {
            // Including what an earlier, failed replacement left serving.
            self.release(manifest, &self.left_behind(manifest).await?, true)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod admission {
    use super::*;

    #[tokio::test]
    async fn delete_retries_only_if_the_controller_updated_status() -> Result<()> {
        use k8s_openapi::api::apps::v1::Deployment;
        use kube::{Client, Config, api::ApiResource};
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method},
        };

        let current = json!({
            "apiVersion":"apps/v1","kind":"Deployment",
            "metadata":{"name":"api","uid":"original","resourceVersion":"11",
                "annotations":{OWNER:"mine"}},
            "spec":{"replicas":2}, "status":{"readyReplicas":1}
        });
        for change in ["status", "uid", "owner", "spec", "unchanged"] {
            let server = MockServer::start().await;
            let api = Api::namespaced_with(
                Client::try_from(Config::new(server.uri().parse().unwrap()))?,
                "test",
                &ApiResource::erase::<Deployment>(&()),
            );
            let mut next = current.clone();
            next["metadata"]["resourceVersion"] = json!("12");
            next["status"]["readyReplicas"] = json!(2);
            next["metadata"]["managedFields"] =
                json!([{"manager":"controller","subresource":"status"}]);
            match change {
                "uid" => next["metadata"]["uid"] = json!("other"),
                "owner" => next["metadata"]["annotations"][OWNER] = json!("theirs"),
                "spec" => next["spec"]["replicas"] = json!(1),
                "unchanged" => next = current.clone(),
                _ => {}
            }
            let revision = |version| {
                body_partial_json(json!({
                    "preconditions":{"uid":"original","resourceVersion":version},
                    "propagationPolicy":"Foreground"
                }))
            };
            Mock::given(method("DELETE"))
                .and(revision("11"))
                .respond_with(ResponseTemplate::new(409).set_body_json(json!({
                    "apiVersion":"v1","kind":"Status","status":"Failure","reason":"Conflict",
                    "code":409, "message":"resourceVersion conflict"
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&next))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("DELETE"))
                .and(revision("12"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&next))
                .expect(u64::from(change == "status"))
                .mount(&server)
                .await;
            let result =
                delete_revision(&api, &serde_json::from_value(current.clone())?, false).await;
            assert_eq!(result.is_ok(), change == "status", "{change} {result:?}");
            server.verify().await;
        }
        Ok(())
    }

    #[test]
    fn rejected_objects_are_described_by_field_without_values() -> Result<()> {
        let status = |code: u16, reason: &str, field: &str, message: &str| {
            serde_json::from_value::<kube::core::Status>(json!({
                "code":code,"reason":"Invalid","message":format!("Job.batch \"once\" is invalid: {message}"),
                "details":{"name":"once","group":"batch","kind":"Job",
                    "causes":[{"reason":reason,"field":field,"message":message}]}
            }))
        };
        let template = status(
            422,
            "FieldValueInvalid",
            "spec.template",
            r#"Invalid value: {"Env":[{"Name":"TOKEN","Value":"plain-env-value"}]}: field is immutable"#,
        )?;
        let pod = status(
            422,
            "FieldValueForbidden",
            "spec",
            "Forbidden: pod updates may not change fields other than `spec.containers[*].image`\n-  \"plain-env-value\"",
        )?;
        let port = status(
            422,
            "FieldValueInvalid",
            "spec.template.spec.containers[0].ports[0].containerPort",
            "Invalid value: 70000: must be between 1 and 65535, inclusive",
        )?;
        for (status, expected) in [
            (template, "spec.template: invalid value"),
            (
                pod,
                "spec: Forbidden: pod updates may not change fields other than",
            ),
            (port, "containerPort: invalid value"),
        ] {
            let text = classify(kube::Error::Api(Box::new(status))).to_string();
            assert!(
                text.contains("Job once (422 Invalid)") && text.contains(expected),
                "{text}"
            );
            assert!(
                !text.contains("plain-env") && !text.contains("70000"),
                "{text}"
            );
        }
        Ok(())
    }

    #[test]
    fn other_refusals_never_echo_the_api_message() -> Result<()> {
        let refusal = |code: u16, reason: &str, message: &str, details: Value| {
            serde_json::from_value::<Status>(json!({
                "code":code,"reason":reason,"message":message,"details":details
            }))
        };
        let job = json!({"name":"once","group":"batch","kind":"jobs"});
        for (status, expected) in [
            (
                refusal(
                    400,
                    "BadRequest",
                    "admission webhook \"policy.example\" denied the request: TOKEN=plain-env-value is not allowed",
                    json!(null),
                )?,
                "Kubernetes refused the request (400 BadRequest)",
            ),
            (
                refusal(
                    403,
                    "Forbidden",
                    "admission webhook \"policy.example\" denied the request: image plain-env-value",
                    job.clone(),
                )?,
                "Kubernetes refused jobs once (403 Forbidden)",
            ),
            (
                refusal(
                    409,
                    "AlreadyExists",
                    "jobs.batch \"once\" plain-env-value",
                    job.clone(),
                )?,
                "Kubernetes refused jobs once (409 AlreadyExists)",
            ),
            (
                refusal(
                    400,
                    "BadRequest",
                    "plain-env-value",
                    json!({"name":"once","kind":"jobs",
                    "causes":[{"reason":"FieldValueInvalid","field":"spec.template","message":"plain-env-value"}]}),
                )?,
                "spec.template: invalid value",
            ),
        ] {
            let text = classify(kube::Error::Api(Box::new(status))).to_string();
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("plain-env-value"), "{text}");
        }
        Ok(())
    }

    #[test]
    fn only_listed_kinds_and_fields_are_recreated() -> Result<()> {
        // apiVersion, kind, Service type or Job condition, cause, recreated
        let cases = "
            v1 Service ClusterIP FieldValueInvalid spec.clusterIPs[0] yes
            v1 Service NodePort FieldValueInvalid spec.clusterIPs[0] no
            v1 Service ClusterIP FieldValueInvalid spec.ports[0].port no
            apps/v1 Deployment - FieldValueInvalid spec.selector yes
            apps/v1 Deployment - FieldValueRequired spec.selector no
            apps/v1 DaemonSet - FieldValueInvalid spec.selector no
            apps/v1 StatefulSet - FieldValueForbidden spec no
            batch/v1 Job Complete FieldValueInvalid spec.template yes
            batch/v1 Job Failed FieldValueInvalid spec.template.spec yes
            batch/v1 Job - FieldValueInvalid spec.template no
            batch/v1 Job Complete FieldValueInvalid spec.completions no
            v1 ConfigMap - FieldValueForbidden data yes
            rbac.authorization.k8s.io/v1 RoleBinding - FieldValueInvalid roleRef yes
            rbac.authorization.k8s.io/v1 ClusterRoleBinding - FieldValueInvalid roleRef yes
            v1 PersistentVolumeClaim - FieldValueForbidden spec no
            v1 PersistentVolume - FieldValueForbidden spec.persistentvolumesource no
            v1 Namespace - FieldValueInvalid metadata.name no
            v1 Pod - FieldValueForbidden spec no
            example.org/v1 Database - FieldValueInvalid spec.size no
            apiextensions.k8s.io/v1 CustomResourceDefinition - FieldValueInvalid spec.scope no";
        for case in cases.trim().lines() {
            let [version, kind, state, reason, field, expected] =
                case.split_whitespace().collect::<Vec<_>>()[..]
            else {
                panic!("{case}");
            };
            let manifest =
                Manifest::new(json!({"apiVersion":version,"kind":kind,"metadata":{"name":"x"}}))?;
            let live = json!({"spec":{"type":state},"status":{"conditions":[{"type":state,"status":"True"}]}});
            let cause = StatusCause {
                reason: reason.into(),
                field: field.into(),
                message: String::new(),
            };
            assert_eq!(
                recreatable(&manifest, &live, &cause),
                expected == "yes",
                "{case}"
            );
        }
        Ok(())
    }

    #[test]
    fn executable_identity_and_inputs_cannot_be_substituted() -> Result<()> {
        for field in ["containers", "initContainers", "ephemeralContainers"] {
            let pod = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"pod"},
                "spec":{field:[{"name":"web","image":"web","command":["server"],
                    "args":["start"],"env":[{"name":"MODE","value":"dev"}]}]}});
            let manifest = Manifest::new(&pod)?;
            let mut actual = pod.clone();
            actual["spec"][field][0]["terminationMessagePath"] = json!("/dev/termination-log");
            actual["spec"]["serviceAccountName"] = json!("default");
            check_admission(&manifest, &actual)?;
            for path in ["image", "command/0", "args/0", "env/0/value"] {
                let mut changed = actual.clone();
                *changed
                    .pointer_mut(&format!("/spec/{field}/0/{path}"))
                    .unwrap() = json!("unexpected-value");
                let err = check_admission(&manifest, &changed)
                    .unwrap_err()
                    .to_string();
                assert!(err.contains(&format!("{field}.web.")), "{err}");
                assert!(!err.contains("unexpected-value"));
            }
            actual["spec"][field][0]["env"] = json!([
                {"name":"MODE","value":"dev"},
                {"name":"OTHER","valueFrom":{"secretKeyRef":{"name":"unexpected-value","key":"pass"}}}
            ]);
            let err = check_admission(&manifest, &actual).unwrap_err().to_string();
            assert!(
                err.contains("env[1]") && !err.contains("unexpected-value"),
                "{err}"
            );
        }
        Ok(())
    }

    #[test]
    fn policy_defaults_are_equivalent_but_new_routes_are_not() -> Result<()> {
        let policy = json!({"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy",
            "metadata":{"name":"network"},"spec":{"ingress":[{"ports":[{"port":80}]}]}});
        let manifest = Manifest::new(&policy)?;
        let mut actual = policy;
        actual["spec"]["policyTypes"] = json!(["Ingress"]);
        actual["spec"]["podSelector"] = json!({});
        actual["spec"]["ingress"][0]["ports"][0]["protocol"] = json!("TCP");
        check_admission(&manifest, &actual)?;
        actual["spec"]["ingress"][0]["ports"][0]["port"] = json!(81);
        assert!(check_admission(&manifest, &actual).is_err());
        let mut route = json!({"apiVersion":"networking.k8s.io/v1","kind":"Ingress",
            "metadata":{"name":"traffic"},"spec":{"rules":[{"host":"web.test"}]}});
        let manifest = Manifest::new(&route)?;
        route["spec"]["rules"][0]["host"] = json!("public.test");
        assert!(check_admission(&manifest, &route).is_err());
        Ok(())
    }
}
