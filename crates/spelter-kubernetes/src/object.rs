use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use kube::{
    Api, ResourceExt,
    api::{DeleteParams, DynamicObject, Patch, PatchParams, PostParams, Preconditions},
    core::{Status, response::StatusCause},
};
use serde_json::{Value, json};
use spelter::{
    Apply, Delete, Error, Forecast, Found, Holder, Identity, Observe, Planning, Provider, Result,
    bail,
};
use tokio::time::{Instant, sleep};

use crate::{
    Kubernetes, Manifest, ObjectAttrs,
    manifest::{OWNER, ObjectKind, STACK},
    rollout::{Restarts, deployment, rolling_deployment},
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ManagedFieldsEntry;

/// The versions of the Secrets that a long-running pod template reads.
pub(crate) const SECRETS: &str = "spelter.run/secrets";

/// Who writes an object: one instance of a resource, in one stack and stage.
#[derive(Clone, Copy)]
pub(crate) struct Owner<'a> {
    pub instance: &'a str,
    stack: &'a str,
    stage: &'a str,
}

impl<'a> From<Identity<'a>> for Owner<'a> {
    fn from(identity: Identity<'a>) -> Self {
        Owner {
            instance: identity.instance,
            stack: identity.stack,
            stage: identity.stage,
        }
    }
}

impl Owner<'_> {
    /// The value of [`STACK`] on what this owner writes.
    pub(crate) fn stack(&self) -> String {
        format!("{}/{}", self.stack, self.stage)
    }
}

impl Manifest {
    fn desired(&self, owner: Owner<'_>) -> Value {
        let mut desired = self.0.clone();
        desired["metadata"]["annotations"][OWNER] = json!(owner.instance);
        desired["metadata"]["annotations"][STACK] = json!(owner.stack());
        desired
    }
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

fn ttl(manifest: &Manifest) -> Option<u64> {
    if (manifest.group_version().0, manifest.kind()) != ("batch", "Job") {
        return None;
    }
    manifest.as_json()["spec"]["ttlSecondsAfterFinished"].as_u64()
}

/// The first condition of this type and status.
fn condition<'a>(status: &'a Value, kind: &str, truth: &str) -> Option<&'a Value> {
    status["conditions"]
        .as_array()?
        .iter()
        .find(|c| c["type"] == kind && c["status"] == truth)
}

fn changes_only_pod_management(prior: &Manifest, manifest: &Manifest) -> bool {
    if (manifest.group_version().0, manifest.kind()) != ("apps", "StatefulSet") {
        return false;
    }
    let mut before = prior.as_json()["spec"].clone();
    let after = &manifest.as_json()["spec"];
    if before["podManagementPolicy"] == after["podManagementPolicy"] {
        return false;
    }
    if after["podManagementPolicy"].is_null() {
        if let Some(fields) = before.as_object_mut() {
            fields.remove("podManagementPolicy");
        }
    } else {
        before["podManagementPolicy"] = after["podManagementPolicy"].clone();
    }
    before == *after
}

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

/// Create `desired` as a dry run. Nothing is stored.
async fn try_create(
    api: &Api<DynamicObject>,
    owner: &str,
    desired: Value,
) -> Result<kube::Result<DynamicObject>> {
    let params = PostParams {
        dry_run: true,
        field_manager: Some(format!("spelter-{owner}")),
    };
    Ok(api.create(&params, &serde_json::from_value(desired)?).await)
}

/// An update that Kubernetes refuses. If it would accept the same object
/// new, the refusal is about changing it in place, and so it is when a new
/// object would be refused only for another reason, such as a full quota
/// or an admission webhook: the change is named first, then that reason.
/// An object that Kubernetes would not accept new either is reported as
/// such.
async fn refused(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    owner: Owner<'_>,
    status: &Status,
) -> Result<Error> {
    const ADVICE: &str = "Kubernetes takes that only in a new object, and Spelter recreates one \
         only where nothing it holds is lost. Declare a new object beside it, or delete it \
         yourself if what it holds can go, and deploy again";
    // A refusal that names no field, such as an admission policy's, is not
    // about changing the object in place.
    let fields = status.details.iter().flat_map(|details| &details.causes);
    if fields.clone().all(|cause| cause.field.is_empty()) {
        return Ok(classify(kube::Error::Api(Box::new(status.clone()))));
    }
    Ok(
        match try_create(api, owner.instance, manifest.desired(owner)).await? {
            // Validation and admission run before the name is checked.
            Err(kube::Error::Api(new)) if new.code == 409 => in_place(manifest, status, ADVICE),
            Err(kube::Error::Api(new)) if new.code == 422 => classify(kube::Error::Api(new)),
            Err(error) => {
                let new = classify(error);
                in_place(
                    manifest,
                    status,
                    &format!("{ADVICE}. A new object would be refused too: {new}"),
                )
            }
            Ok(_) => in_place(manifest, status, ADVICE),
        },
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
    let subject = match details {
        Some(d) if !d.name.is_empty() => format!("{} {}", d.kind, d.name),
        _ => "the request".into(),
    };
    let mut text = format!(
        "Kubernetes refused {subject} ({} {})",
        status.code, status.reason
    );
    for (i, cause) in details.iter().flat_map(|d| &d.causes).enumerate() {
        text.push_str(if i == 0 { ": " } else { "; " });
        // A validating admission policy's denial is the reason that the
        // cluster's administrator wrote for it, so it is said.
        if let Some(policy) = policy_denial(&cause.message) {
            text.push_str(policy);
            continue;
        }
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
        match cause.field.as_str() {
            "" => text.push_str(problem),
            field => text.push_str(&format!("{field}: {problem}")),
        }
    }
    if details.is_none_or(|details| details.causes.is_empty())
        && let Some(policy) = policy_denial(&status.message)
    {
        text.push_str(&format!(": {policy}"));
    }
    text
}

/// The denial of a validating admission policy in a refusal's message, to
/// its first line: which policy and binding denied the request, and why.
fn policy_denial(message: &str) -> Option<&str> {
    let start = message.find("ValidatingAdmissionPolicy '")?;
    Some(first_line(&message[start..]))
}

pub(crate) fn classify(error: kube::Error) -> Error {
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
        .filter(|field| !field.is_empty())
        .collect::<Vec<_>>();
    // A refusal that names no field, such as an admission policy's, is not
    // about changing a field in place: say what refused it.
    if fields.is_empty() {
        return Error::conflict(format!(
            "{}: {}. {advice}",
            manifest.key(),
            describe(status)
        ));
    }
    Error::conflict(format!(
        "{} cannot change {} in place. {advice}",
        manifest.key(),
        fields.join(", ")
    ))
}

/// Whether the controller has acted on the latest spec. Until then a
/// Deployment's status and revision describe the previous one.
fn observed(object: &DynamicObject) -> bool {
    object.data["status"]["observedGeneration"]
        .as_i64()
        .unwrap_or_default()
        >= object.metadata.generation.unwrap_or_default()
}

fn readiness(manifest: &Manifest, object: &DynamicObject) -> Result<bool> {
    let status = &object.data["status"];
    let condition = |kind: &str, truth: &str| condition(status, kind, truth);
    let observed = || observed(object);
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

pub(crate) fn owned(object: &DynamicObject, owner: &str, attrs: Option<&ObjectAttrs>) -> bool {
    object.annotations().get(OWNER).is_some_and(|o| o == owner)
        && attrs.is_none_or(|a| object.metadata.uid.as_deref() == Some(&a.uid))
}

/// Whether Spelter's field manager for the generation `instance` set the
/// owner annotation on this object.
///
/// This is the evidence that a generation other than the requested one
/// wrote the object, and so that the stack may take it back. The
/// annotations alone are not: anyone can copy them onto another object.
/// The API server records who set each field, and a person who copies
/// the annotations, with `kubectl annotate`, `edit`, `apply` or `create`
/// from a saved manifest, sets them under that tool's manager. Even a
/// manifest saved with its managed fields does not carry them over: a
/// create or an update gives every field it sets to the manager that sent
/// it. Only a request that names `spelter-{instance}` as its manager, or
/// rewrites the managed fields themselves, can make a copy pass, and
/// either is a deliberate act by someone who may already write the object.
fn written_by(object: &DynamicObject, instance: &str) -> bool {
    let manager = format!("spelter-{instance}");
    let field = format!("f:{OWNER}");
    object
        .metadata
        .managed_fields
        .iter()
        .flatten()
        .any(|entry| {
            entry.manager.as_deref() == Some(&manager)
                && entry.fields_v1.as_ref().is_some_and(|fields| {
                    fields.0["f:metadata"]["f:annotations"]
                        .get(&field)
                        .is_some()
                })
        })
}

/// Who holds a live object, for the generation `owner`, as far as the
/// object says.
///
/// Spelter writes its generation's instance and its stack and stage on
/// everything it applies. An object whose annotations name another stack
/// or stage is that stack's, whether it is live there or was kept, which
/// only its state knows: it must not be displaced, whoever set the
/// annotations. Evidence is needed only to take an object: one of this
/// stack and stage is another generation's when that generation's field
/// manager set its owner annotation, and the engine decides from its rows
/// whether a resource still holds it or it was let go. Copied annotations
/// are no such evidence, and the object is anyone's. A namespace takes
/// everything in it with it, so one that Spelter did not write is never
/// taken over.
fn holder(
    manifest: &Manifest,
    object: &DynamicObject,
    owner: Owner<'_>,
    attrs: Option<&ObjectAttrs>,
) -> Holder {
    if owned(object, owner.instance, attrs) {
        return Holder::Ours;
    }
    let annotations = object.annotations();
    if let Some(stack) = annotations.get(STACK)
        && *stack != owner.stack()
    {
        return Holder::Claimed(match stack.rsplit_once('/') {
            Some((stack, stage)) => format!("stack {stack}, stage {stage}"),
            None => format!("stack {stack}"),
        });
    }
    match annotations.get(OWNER) {
        Some(instance) if annotations.contains_key(STACK) && written_by(object, instance) => {
            if instance == owner.instance {
                // Written for this generation, with another UID.
                Holder::Foreign
            } else {
                Holder::Generation(instance.clone())
            }
        }
        _ if manifest.kind() == "Namespace" && manifest.group_version().0.is_empty() => {
            Holder::Claimed(format!(
                "whoever made namespace {}: a namespace takes everything in it with it, so \
                 Spelter takes over only one it wrote",
                manifest.name()
            ))
        }
        _ => Holder::Foreign,
    }
}

/// Take back an object that this stack released: its earlier
/// generation's field manager becomes this one's, so that applying the
/// same fields again is no conflict with itself, and its owner annotation
/// names this generation. One write, pinned to the UID and revision that
/// the adoption checked: if it is refused, the object is as it was, and
/// the earlier generation's evidence with it.
async fn take_back(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    object: &DynamicObject,
    owner: Owner<'_>,
) -> Result<DynamicObject> {
    let Some(earlier) = object.annotations().get(OWNER) else {
        return Ok(object.clone());
    };
    let path = format!("/metadata/annotations/{}", OWNER.replace('/', "~1"));
    let mut operations = vec![
        json!({"op":"test","path":"/metadata/uid","value":object.metadata.uid}),
        json!({"op":"test","path":"/metadata/resourceVersion","value":object.metadata.resource_version}),
        json!({"op":"test","path":path,"value":earlier}),
        json!({"op":"replace","path":path,"value":owner.instance}),
    ];
    let (earlier, manager) = (
        format!("spelter-{earlier}"),
        format!("spelter-{}", owner.instance),
    );
    let fields = object
        .metadata
        .managed_fields
        .as_deref()
        .unwrap_or_default();
    for (index, entry) in fields.iter().enumerate() {
        if entry.manager.as_deref() == Some(&earlier) {
            let path = format!("/metadata/managedFields/{index}/manager");
            operations.push(json!({"op":"test","path":path,"value":earlier}));
            operations.push(json!({"op":"replace","path":path,"value":manager}));
        }
    }
    // The annotation this write changes is set under this generation's
    // manager, which is the evidence that it wrote it.
    let params = PatchParams {
        field_manager: Some(manager),
        ..PatchParams::default()
    };
    api.patch(
        manifest.name(),
        &params,
        &Patch::<Value>::Json(serde_json::from_value(json!(operations))?),
    )
    .await
    .map_err(classify)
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

/// The declared manifest with what the API server fills in by default,
/// such as a claim template's volume mode: a dry run that creates the
/// object records, under the request's own field manager, every field the
/// request set once defaulting is done and before admission runs, and the
/// values the server gave them. What admission changed is not recorded
/// under any manager, and a field the program declared keeps its declared
/// value: neither is taken for a default. A mutation of a field that the
/// server defaults and the program does not declare is not told from the
/// default.
async fn defaulted(api: &Api<DynamicObject>, manifest: &Manifest, instance: &str) -> Result<Value> {
    let manager = format!("spelter-{instance}");
    let mut desired = manifest.as_json().clone();
    let metadata = desired["metadata"].as_object_mut().unwrap();
    metadata.remove("name");
    metadata.insert(
        "generateName".into(),
        json!(format!("{}-", manifest.name())),
    );
    let params = PostParams {
        dry_run: true,
        field_manager: Some(manager.clone()),
    };
    let object = api
        .create(&params, &serde_json::from_value(desired)?)
        .await
        .map_err(classify)?;
    let created = serde_json::to_value(&object)?;
    let set = created["metadata"]["managedFields"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["manager"] == manager.as_str() && entry["operation"] == "Update")
        .map(|entry| keep(&created, &entry["fieldsV1"]));
    let mut declared = manifest.as_json().clone();
    if let Some(mut set) = set {
        if let Some(set) = set.as_object_mut() {
            set.remove("metadata");
        }
        fill(&mut declared, &set);
    }
    Ok(declared)
}

/// Add to `declared` what `server` has where `declared` has nothing.
fn fill(declared: &mut Value, server: &Value) {
    match (declared, server) {
        (Value::Object(declared), Value::Object(server)) => {
            for (key, value) in server {
                match declared.get_mut(key) {
                    Some(mine) => fill(mine, value),
                    None => {
                        declared.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        // The server keeps the items of a list in the order sent.
        (Value::Array(declared), Value::Array(server)) if declared.len() == server.len() => {
            for (mine, theirs) in declared.iter_mut().zip(server) {
                fill(mine, theirs);
            }
        }
        _ => {}
    }
}

/// `value` with only the fields that `fields`, a merged `fieldsV1` record,
/// names. A field named with nothing beneath it is kept whole.
fn keep(value: &Value, fields: &Value) -> Value {
    let Some(names) = fields.as_object() else {
        return value.clone();
    };
    if names.is_empty() {
        return value.clone();
    }
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter_map(|(key, value)| {
                    let below = names.get(&format!("f:{key}"))?;
                    Some((key.clone(), keep(value, below)))
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    let (_, below) = names
                        .iter()
                        .find(|(name, _)| names_item(name, item, index))?;
                    Some(keep(item, below))
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Whether a `fieldsV1` key names this item of a list: by its key fields,
/// its value or its index.
fn names_item(name: &str, item: &Value, index: usize) -> bool {
    if let Some(keys) = name.strip_prefix("k:") {
        let Ok(Value::Object(keys)) = serde_json::from_str::<Value>(keys) else {
            return false;
        };
        keys.iter()
            .all(|(field, value)| item.get(field) == Some(value))
    } else if let Some(value) = name.strip_prefix("v:") {
        serde_json::from_str::<Value>(value).is_ok_and(|value| value == *item)
    } else if let Some(at) = name.strip_prefix("i:") {
        at.parse() == Ok(index)
    } else {
        false
    }
}

/// Whether admission left what the program declares as declared: refused
/// with the first field it changed. What the API server fills in by
/// default is asked of the server only where the declared fields alone
/// differ, and only for a field whose default Spelter does not know: the
/// server's answer went through the same admission, so a policy that
/// changes a field the server defaults would pass as that default.
async fn admitted(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    instance: &str,
    live: &Value,
) -> Result<()> {
    use crate::inspect::admission_fields;
    let mut declared = admission_fields(manifest.as_json());
    if check_admission(manifest, declared.as_ref(), live).is_ok() {
        return Ok(());
    }
    let server = defaulted(api, manifest, instance).await?;
    if let (Some(declared), Some(server)) = (&mut declared, admission_fields(&server)) {
        fill(declared, &server);
    }
    check_admission(manifest, declared.as_ref(), live)
}

/// [`admitted`], as a yes or a no. A refusal is a no; a failed read is an
/// error.
async fn admission_holds(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    instance: &str,
    live: &DynamicObject,
) -> Result<bool> {
    match admitted(api, manifest, instance, &serde_json::to_value(live)?).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == spelter::ErrorKind::Conflict => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the admitted object `live` has what the projection `declared`
/// of the program's object has, with its known defaults.
fn check_admission(manifest: &Manifest, declared: Option<&Value>, live: &Value) -> Result<()> {
    use crate::inspect::{admission_fields, without_token};
    let declared = declared.cloned();
    let mut admitted = admission_fields(live);
    if let Some(admitted) = &mut admitted {
        without_token(manifest.as_json(), declared.as_ref(), admitted);
    }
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
    admitted: bool,
) -> Result<ObjectAttrs> {
    let live = serde_json::to_value(object)?;
    let data = project(&manifest.0, &live);
    let rolled = live["spec"]["template"]["metadata"]["annotations"][SECRETS].as_str();
    // Keep ownership observable so an operator can still remove the object.
    // A changed control must participate even if all declared fields match.
    let digest = if !admitted {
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
    owner: Owner<'_>,
    manager: &str,
    current: Option<&DynamicObject>,
    dry_run: bool,
    secrets: Option<&str>,
) -> Result<std::result::Result<DynamicObject, Box<Status>>> {
    let manager = format!("spelter-{manager}");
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
        let (Some(mut version), Some(uid)) = (current.resource_version(), &current.metadata.uid)
        else {
            bail!("{} has no resourceVersion or UID", manifest.key());
        };
        desired["metadata"]["uid"] = json!(uid);
        let mut params = PatchParams::apply(&manager).validation_strict();
        params.dry_run = dry_run;
        let mut attempts = 0..8;
        loop {
            if attempts.next().is_none() {
                bail!("{} kept changing during the update", manifest.key());
            }
            desired["metadata"]["resourceVersion"] = json!(version);
            let patch = Patch::Apply(desired.clone());
            match api.patch(manifest.name(), &params, &patch).await {
                Err(kube::Error::Api(status)) => {
                    if let Some(conflict) = manager_conflict(manifest, &status) {
                        return Err(conflict);
                    }
                    if status.code == 422 {
                        return Ok(Err(status));
                    }
                    match status_only(api, current, status, &version).await? {
                        Some(next) => version = next,
                        None => bail!(
                            "{} disappeared during an update. Plan again",
                            manifest.key()
                        ),
                    }
                }
                result => break result.map_err(classify),
            }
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
    admitted(
        api,
        manifest,
        owner.instance,
        &serde_json::to_value(&object)?,
    )
    .await?;
    Ok(Ok(object))
}

/// Validate a replacement while an earlier generation still holds the name,
/// or an object this stack let go and takes back. A server-generated name
/// lets the API server and admission check the whole object as a create,
/// and returns it for the admission check. A definition's name is its
/// plural and group, and an API service's its version and group, so no
/// generated name can stand in for them: they are checked as they are
/// applied. Neither is ever replaced, so this is only a take-back.
async fn validate_fresh(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    owner: Owner<'_>,
) -> Result<()> {
    if matches!(
        (manifest.group_version().0, manifest.kind()),
        ("apiextensions.k8s.io", "CustomResourceDefinition")
            | ("apiregistration.k8s.io", "APIService")
    ) {
        return Ok(());
    }
    let mut desired = manifest.desired(owner);
    let metadata = desired["metadata"].as_object_mut().unwrap();
    metadata.remove("name");
    metadata.insert(
        "generateName".into(),
        json!(format!("{}-", manifest.name())),
    );
    let object = try_create(api, owner.instance, desired)
        .await?
        .map_err(classify)?;
    admitted(
        api,
        manifest,
        owner.instance,
        &serde_json::to_value(&object)?,
    )
    .await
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
        let ours = |entry: &ManagedFieldsEntry, operation: &str| {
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

/// A write pinned to a revision of `seen` was refused. Controllers report
/// status in between, particularly while pods start or crash. If only that
/// changed, the revision to pin next, or none if the object has gone.
/// Anything else is the refusal.
async fn status_only(
    api: &Api<DynamicObject>,
    seen: &DynamicObject,
    refusal: Box<Status>,
    pinned: &str,
) -> Result<Option<String>> {
    let Some(fresh) = existing(api, &seen.name_any()).await? else {
        return Ok(None);
    };
    let version = fresh.resource_version();
    if refusal.code != 409
        || version.as_deref() == Some(pinned)
        || without_status(fresh) != without_status(seen.clone())
    {
        return Err(classify(kube::Error::Api(refusal)));
    }
    Ok(version)
}

/// Set the `orphan` finalizer on a definition, so that what names it as
/// owner stays when it goes: the API server does not honour
/// `propagationPolicy: Orphan` on a definition's deletion, and the garbage
/// collector acts on the finalizer whoever set it. See
/// <https://kubernetes.io/docs/concepts/architecture/garbage-collection/#orphaned-dependents>.
async fn orphaning(api: &Api<DynamicObject>, object: &DynamicObject) -> Result<DynamicObject> {
    let finalizers = object.metadata.finalizers.as_deref().unwrap_or_default();
    if finalizers.iter().any(|finalizer| finalizer == "orphan") {
        return Ok(object.clone());
    }
    let add = if finalizers.is_empty() {
        json!({"op":"add","path":"/metadata/finalizers","value":["orphan"]})
    } else {
        json!({"op":"add","path":"/metadata/finalizers/-","value":"orphan"})
    };
    let operations = json!([
        {"op":"test","path":"/metadata/uid","value":object.metadata.uid},
        {"op":"test","path":"/metadata/resourceVersion","value":object.metadata.resource_version},
        add,
    ]);
    api.patch(
        &object.name_any(),
        &PatchParams::default(),
        &Patch::<Value>::Json(serde_json::from_value(operations)?),
    )
    .await
    .map_err(classify)
}

pub(crate) async fn existing(
    api: &Api<DynamicObject>,
    name: &str,
) -> Result<Option<DynamicObject>> {
    match api.get(name).await {
        Ok(object) => Ok(Some(object)),
        Err(kube::Error::Api(status)) if status.code == 404 => Ok(None),
        Err(error) => Err(classify(error)),
    }
}

async fn delete_revision(
    api: &Api<DynamicObject>,
    object: &DynamicObject,
    orphan: bool,
) -> Result<()> {
    let (Some(uid), Some(mut version)) = (object.uid(), object.resource_version()) else {
        bail!("{} has no resourceVersion or UID", object.name_any());
    };
    for _ in 0..8 {
        let params = DeleteParams {
            preconditions: Some(Preconditions {
                resource_version: Some(version.clone()),
                uid: Some(uid.clone()),
            }),
            ..if orphan {
                DeleteParams::orphan()
            } else if object.types.as_ref().is_some_and(|t| {
                t.api_version
                    .split_once('/')
                    .is_some_and(|(group, _)| !crate::contents::builtin(group))
            }) {
                DeleteParams::background()
            } else {
                DeleteParams::foreground()
            }
        };
        match api.delete(&object.name_any(), &params).await {
            Ok(_) => return Ok(()),
            Err(kube::Error::Api(status)) if status.code == 404 => return Ok(()),
            Err(kube::Error::Api(status)) => {
                match status_only(api, object, status, &version).await? {
                    Some(next) => version = next,
                    None => return Ok(()),
                }
            }
            Err(error) => return Err(classify(error)),
        }
    }
    bail!("{} kept changing during deletion", object.name_any())
}

impl Kubernetes {
    /// Poll `done` until it holds, for at most the provider's timeout.
    pub(crate) async fn until<F: Future<Output = Result<bool>>>(
        &self,
        what: &str,
        manifest: &Manifest,
        mut done: impl FnMut() -> F,
    ) -> Result<()> {
        let start = Instant::now();
        while !done().await? {
            if start.elapsed() >= self.timeout {
                bail!("{}: timed out waiting for {what}", manifest.key());
            }
            let delay = if start.elapsed() < Duration::from_secs(5) {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(300)
            };
            sleep(delay).await;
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
                || (object.metadata.deletion_timestamp.is_some() && ttl(manifest).is_none())
            {
                return Err(Error::conflict(format!(
                    "{} changed owner during rollout",
                    manifest.key()
                )));
            }
            let ready = match readiness(manifest, &object) {
                // A failed Job says why, from what its container wrote.
                Err(_) if manifest.kind() == "Job" && manifest.group_version().0 == "batch" => {
                    let failed = condition(&object.data["status"], "Failed", "True");
                    let reason = failed
                        .and_then(|c| c["reason"].as_str())
                        .unwrap_or("Failed");
                    return Err(self.failed_job(manifest, &object, reason).await);
                }
                ready => ready,
            };
            // Never blame the new revision for the crashes of the one before.
            if let Some(restarts) = restarts
                && observed(&object)
            {
                self.check_containers(manifest, &object, restarts).await?;
            }
            if ready? {
                admitted(api, manifest, owner, &serde_json::to_value(&object)?).await?;
                return attributes(manifest, &object, secrets, true);
            }
            if start.elapsed() >= self.timeout {
                bail!(
                    "{} did not become ready in {:?}. Check pod events and logs",
                    manifest.key(),
                    self.timeout
                );
            }
            let delay = if start.elapsed() < Duration::from_secs(10) {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(500)
            };
            sleep(delay).await;
            object = if ttl(manifest).is_some() {
                use futures_util::StreamExt;
                use kube::api::{WatchEvent, WatchParams};
                let params =
                    WatchParams::default().fields(&format!("metadata.name={}", manifest.name()));
                let revision = object
                    .resource_version()
                    .ok_or_else(|| Error::invalid("Job has no resource version"))?;
                let event = async {
                    let stream = api.watch(&params, &revision).await.map_err(classify)?;
                    let mut stream = std::pin::pin!(stream);
                    while let Some(event) = stream.next().await {
                        match event.map_err(classify)? {
                            WatchEvent::Modified(next)
                            | WatchEvent::Added(next)
                            | WatchEvent::Deleted(next) => return Ok(next),
                            WatchEvent::Bookmark(_) => (),
                            WatchEvent::Error(status) => {
                                return Err(classify(kube::Error::Api(status)));
                            }
                        }
                    }
                    Err(Error::not_ready(format!(
                        "waiting for the result of Job {} before it expires",
                        manifest.name()
                    )))
                };
                tokio::time::timeout(self.timeout.saturating_sub(start.elapsed()), event)
                    .await
                    .map_err(|_| {
                        Error::msg(format!(
                            "timed out waiting for Job {} to finish",
                            manifest.name()
                        ))
                    })??
            } else {
                api.get(manifest.name()).await.map_err(classify)?
            };
        }
    }
}

impl<R: ObjectKind> Provider<R> for Kubernetes {
    fn logs(
        &self,
        target: Observe<'_, R>,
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

    fn physical_key(&self, _: Identity<'_>, props: &crate::ObjectProps) -> Result<String> {
        Ok(props.manifest.key())
    }

    async fn exists(&self, destination: Option<&str>, addresses: &[String]) -> Result<Vec<bool>> {
        if destination != Some(&self.session().await?.destination) {
            return Ok(vec![true; addresses.len()]);
        }
        self.present(addresses).await
    }

    /// What Kubernetes deletes along with the object: everything in a
    /// namespace, a definition's custom resources, the claims that go
    /// with a StatefulSet or follow from the object through owner
    /// references, and a claim's volume. See `contents.rs`.
    async fn contents(&self, request: Delete<'_, R>) -> Result<spelter::Contents> {
        self.contents_of(
            request.props,
            request.identity.into(),
            request.attrs,
            request.reason,
        )
        .await
    }

    async fn observe(&self, req: Observe<'_, R>) -> Result<Option<Found<ObjectAttrs>>> {
        let manifest = &req.props.manifest;
        if !self.definition_present(req.props).await? {
            return Ok(None);
        }
        let api = self.api(manifest).await?;
        let Some(object) = existing(&api, manifest.name()).await? else {
            return Ok(None);
        };
        let secrets = self.secret_versions(manifest).await?;
        let holds = admission_holds(&api, manifest, req.identity.instance, &object).await?;
        let attrs = attributes(manifest, &object, secrets.as_deref(), holds)?;
        Ok(Some(Found {
            attrs,
            holder: holder(manifest, &object, req.identity.into(), req.attrs),
        }))
    }

    async fn plan(&self, req: Planning<'_, R>) -> Result<Forecast<R>> {
        let Some(props) = req.props else {
            return Ok(req.forecast());
        };
        let manifest = &props.manifest;
        let name = manifest.name().to_owned();
        if let Some(prior) = &req.prior
            && prior.props.manifest.key() != manifest.key()
        {
            if let Some(refusal) = manifest.succeeds(&prior.props.manifest) {
                return Err(refusal);
            }
            return Ok(Forecast::<R>::replace().know(|out| &out.name, &name));
        }
        if !self.definition_present(props).await? {
            return Ok(req.forecast().know(|out| &out.name, &name));
        }
        let api = self.api(manifest).await?;
        let current = existing(&api, &name).await?;
        if let (Some(prior), Some(current)) = (req.prior, &current)
            && holder(manifest, current, req.identity.into(), Some(prior.attrs)) != Holder::Ours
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
        let replacing = !req.adopting
            && req.prior.is_none()
            && current.as_ref().is_some_and(|object| {
                object
                    .annotations()
                    .get(OWNER)
                    .is_some_and(|owner| owner != req.identity.instance)
            });
        // An adoption runs the server-side apply that the deploy will run,
        // so that a field another manager holds, or an admission policy,
        // refuses it now. Taking back what this stack let go first gives
        // the earlier generation's fields to this one, so the dry run
        // applies as that generation's manager.
        let manager = match &current {
            Some(object) if req.adopting => {
                match holder(manifest, object, req.identity.into(), None) {
                    Holder::Generation(earlier) => earlier,
                    _ => req.identity.instance.to_owned(),
                }
            }
            _ => req.identity.instance.to_owned(),
        };
        // What the server would leave, by its dry run.
        let mut dry = None;
        if replacing {
            validate_fresh(&api, manifest, req.identity.into()).await?;
        } else if !waiting_for_ns || self.namespace_exists(manifest.namespace().unwrap()).await? {
            let secrets = self.secret_versions(manifest).await?;
            let submitted = submit(
                &api,
                manifest,
                req.identity.into(),
                &manager,
                current.as_ref(),
                true,
                secrets.as_deref(),
            )
            .await?;
            let submitted = match submitted {
                Ok(after) => {
                    dry = Some(after);
                    Ok(())
                }
                Err(status) => Err(status),
            };
            if let Err(status) = submitted {
                let live = serde_json::to_value(&current)?;
                let causes: Vec<_> = status.details.iter().flat_map(|d| &d.causes).collect();
                if let Some(prior) = req.prior
                    && !causes.is_empty()
                    && changes_only_pod_management(&prior.props.manifest, manifest)
                    && causes
                        .iter()
                        .all(|cause| cause.field == "spec" && cause.reason == "FieldValueForbidden")
                {
                    let claims = if live["spec"]["persistentVolumeClaimRetentionPolicy"]["whenDeleted"]
                        == "Delete"
                    {
                        "Its whenDeleted policy deletes its claims and any volumes reclaimed with them."
                    } else {
                        "Its whenDeleted policy keeps its claims."
                    };
                    return Ok(Forecast::<R>::replace_delete_first().know(|out| &out.name, &name)
                        .note("Kubernetes sets podManagementPolicy only when it creates a StatefulSet.")
                        .note(claims));
                }
                if req.prior.is_some()
                    && !causes.is_empty()
                    && causes
                        .iter()
                        .all(|cause| recreatable(manifest, &live, cause))
                {
                    // The plan's changed props name the fields. The same name
                    // cannot exist twice, so the old object goes first.
                    return Ok(Forecast::<R>::replace_delete_first().know(|out| &out.name, &name));
                }
                if let Some(prior) = req.prior
                    && (manifest.group_version().0, manifest.kind()) == ("apps", "StatefulSet")
                    && prior.props.manifest.as_json()["spec"]["volumeClaimTemplates"]
                        != manifest.as_json()["spec"]["volumeClaimTemplates"]
                    && causes
                        .iter()
                        .any(|cause| cause.field == "spec" && cause.reason == "FieldValueForbidden")
                {
                    return Err(Error::conflict(format!(
                        "{} cannot change volumeClaimTemplates in place. Replacing the StatefulSet can detach or delete existing claims and their data. Declare a new StatefulSet and move the data before removing this one",
                        manifest.key()
                    )));
                }
                return Err(refused(&api, manifest, req.identity.into(), &status).await?);
            }
        }
        let mut forecast = req.forecast().know(|out| &out.name, &name);
        if let Some(seconds) = ttl(manifest) {
            forecast = forecast.note(format!(
                "this Job deletes itself {seconds} s after it finishes (ttlSecondsAfterFinished)"
            ));
        }
        let spec = dry
            .as_ref()
            .map_or_else(|| &manifest.as_json()["spec"], |obj| &obj.data["spec"]);
        let check = match (manifest.group_version().0, manifest.kind()) {
            ("apps", "StatefulSet") => {
                spec["persistentVolumeClaimRetentionPolicy"]["whenScaled"] == "Delete"
            }
            ("autoscaling", "HorizontalPodAutoscaler") => crate::contents::bounds_set(spec),
            ("", "PersistentVolume") => spec["persistentVolumeReclaimPolicy"] == "Delete",
            _ => false,
        };
        if check {
            let (taken, reason) = self
                .written(manifest, req.identity.into(), spec, current.as_ref())
                .await?;
            forecast = forecast.takes(taken).recheck();
            if let Some(reason) = reason {
                forecast = forecast.note(reason);
            }
        }
        Ok(forecast)
    }

    async fn apply(&self, req: Apply<'_, R>) -> Result<ObjectAttrs> {
        let manifest = &req.props.manifest;
        let api = self.api(manifest).await?;
        let mut current = existing(&api, manifest.name()).await?;
        if req.prior.is_some() && current.is_none() {
            return Err(Error::conflict(format!(
                "{} disappeared during an update. Plan again",
                manifest.key()
            )));
        }
        let secrets = self.secret_versions(manifest).await?;
        let secrets = secrets.as_deref();
        if let Some(object) = &current {
            // Adoption takes the object that planning observed, held by the
            // same holder it found: one that no Spelter stack wrote, or one
            // that another generation of this stack and stage wrote and the
            // engine found no resource holding.
            let unchanged = req
                .attrs
                .is_some_and(|attrs| object.metadata.uid.as_deref() == Some(&attrs.uid));
            let holder = holder(manifest, object, req.identity.into(), req.attrs);
            let taking_back = matches!(holder, Holder::Generation(_));
            let adopting = req.adopting && unchanged && (holder == Holder::Foreign || taking_back);
            if !adopting && holder != Holder::Ours {
                return Err(Error::conflict(format!(
                    "{} changed ownership or UID",
                    manifest.key()
                )));
            }
            if adopting && let Holder::Generation(earlier) = &holder {
                // What planning checked, again, before the take-back writes.
                submit(
                    &api,
                    manifest,
                    req.identity.into(),
                    earlier,
                    Some(object),
                    true,
                    secrets,
                )
                .await?
                .map_err(|status| in_place(manifest, &status, "Plan again"))?;
                current = Some(take_back(&api, manifest, object, req.identity.into()).await?);
            }
        }
        let (restarts, left) = if deployment(manifest) {
            (
                Some(self.restarts(manifest, current.as_ref()).await?),
                Some(self.left_behind(manifest, req.identity.into()).await?),
            )
        } else {
            (None, None)
        };
        let rolling = rolling_deployment(manifest);
        // A planned namespace or CRD may not have existed during review.
        // Re-run admission against the exact object version about to change.
        let write = async |dry_run| {
            let owner = req.identity.into();
            let manager = req.identity.instance;
            submit(
                &api,
                manifest,
                owner,
                manager,
                current.as_ref(),
                dry_run,
                secrets,
            )
            .await?
            .map_err(|status| in_place(manifest, &status, "Plan again"))
        };
        write(true).await?;
        if let Some(left) = &left
            && !rolling
        {
            // recreate(): the old pods stop before the new ones start.
            self.release(manifest, left, true).await?;
        }
        let mut object = write(false).await?;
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
            let left = self.left_behind(manifest, req.identity.into()).await?;
            self.release(manifest, &left, false).await?;
        }
        Ok(attrs)
    }

    async fn delete(&self, req: Delete<'_, R>) -> Result<()> {
        if !self.definition_present(req.props).await? {
            return Ok(());
        }
        let manifest = &req.props.manifest;
        let api = self.api(manifest).await?;
        // Replacing a rolling Deployment, for example to change its selector,
        // must not take its Service down. Its pods keep serving until the
        // replacement is available. A Recreate Deployment stops first. The
        // engine says whether a replacement follows. A removal or a destroy
        // takes the pods with it.
        let handover =
            rolling_deployment(manifest) && req.reason == spelter::DeleteReason::MakingWay;
        // What names a cluster-scoped object as owner can be in any
        // namespace, and a plan does not read them all: nothing follows
        // it. A namespace still takes what is in it: its own finalization
        // deletes that, whatever the policy, and only what names it as
        // owner outside it stays.
        let cluster = manifest.namespace().is_none();
        if let Some(object) = existing(&api, manifest.name()).await? {
            if holder(manifest, &object, req.identity.into(), req.attrs) != Holder::Ours {
                return Err(Error::conflict(format!(
                    "refusing to delete {} after an ownership or UID change",
                    manifest.key()
                )));
            }
            if object.metadata.deletion_timestamp.is_none() {
                let group = manifest.group_version().0;
                let definition = (group, manifest.kind())
                    == ("apiextensions.k8s.io", "CustomResourceDefinition");
                // What names it as owner stays only once the garbage
                // collector watches its kind.
                if (handover || cluster || definition)
                    && let Some(uid) = &object.metadata.uid
                {
                    self.orphan_safe(&BTreeSet::from([uid.clone()]), &manifest.key())
                        .await?;
                }
                let revision = if definition {
                    self.definition_safe(&object).await?;
                    orphaning(&api, &object).await?
                } else {
                    object.clone()
                };
                // What could not be looked into in the namespace does not
                // follow: it and what goes with it are deleted one by one.
                let alone = match (manifest.namespace(), revision.metadata.uid.as_deref()) {
                    (Some(namespace), Some(uid)) if !handover => {
                        let what = (group, manifest.kind(), manifest.name(), uid);
                        self.delete_alone(namespace, what, async || {
                            delete_revision(&api, &revision, true).await
                        })
                        .await?
                    }
                    _ => false,
                };
                if !alone {
                    delete_revision(&api, &revision, handover || cluster).await?;
                }
            }
            let (api, uid) = (&api, &object.metadata.uid);
            self.until("its deletion. Check finalizers", manifest, || async move {
                let remaining = existing(api, manifest.name()).await?;
                Ok(remaining.is_none_or(|left| left.metadata.uid != *uid))
            })
            .await?;
        }
        if deployment(manifest) && !handover {
            // Including what an earlier, failed replacement left serving.
            let left = self.left_behind(manifest, req.identity.into()).await?;
            self.release(manifest, &left, true).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod admission {
    use super::*;

    #[tokio::test]
    async fn writes_retry_only_if_the_controller_updated_status() -> Result<()> {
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
        let manifest = Manifest::new(json!({"apiVersion":"apps/v1","kind":"Deployment",
            "metadata":{"name":"api"},"spec":{"replicas":2}}))?;
        for (change, write) in ["status", "uid", "owner", "spec", "unchanged"]
            .into_iter()
            .flat_map(|change| [(change, "DELETE"), (change, "PATCH")])
        {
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
                body_partial_json(if write == "DELETE" {
                    json!({"preconditions":{"uid":"original","resourceVersion":version},
                        "propagationPolicy":"Foreground"})
                } else {
                    json!({"metadata":{"uid":"original","resourceVersion":version}})
                })
            };
            Mock::given(method(write))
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
            Mock::given(method(write))
                .and(revision("12"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&next))
                .expect(u64::from(change == "status"))
                .mount(&server)
                .await;
            let seen = serde_json::from_value(current.clone())?;
            let result = if write == "DELETE" {
                delete_revision(&api, &seen, false).await
            } else {
                let owner = Owner {
                    instance: "mine",
                    stack: "blog",
                    stage: "test",
                };
                submit(&api, &manifest, owner, "mine", Some(&seen), false, None)
                    .await
                    .map(|_| ())
            };
            assert_eq!(
                result.is_ok(),
                change == "status",
                "{change} {write} {result:?}"
            );
            server.verify().await;
        }
        Ok(())
    }

    #[test]
    fn refusals_are_described_by_field_without_values() -> Result<()> {
        // A webhook's message, or the API server's, that repeats what was sent.
        let echo = "TOKEN=plain-env-value 70000";
        let cases = [
            (
                "422 Invalid",
                "FieldValueInvalid",
                "spec.template",
                "Job once (422 Invalid): spec.template: invalid value",
            ),
            (
                "422 Invalid",
                "FieldValueInvalid",
                "spec.template.spec.containers[0].ports[0].containerPort",
                "containerPort: invalid value",
            ),
            // The API server's own rules are quoted, but not past their first line.
            (
                "422 Invalid",
                "FieldValueForbidden",
                "spec",
                "spec: Forbidden: pod updates may not change fields",
            ),
            (
                "400 BadRequest",
                "FieldValueInvalid",
                "spec.template",
                "Job once (400 BadRequest): spec.template: invalid value",
            ),
            (
                "403 Forbidden",
                "FieldValueForbidden",
                "spec",
                "Job once (403 Forbidden): spec: forbidden. Check what",
            ),
            (
                "409 Conflict",
                "",
                "",
                "Job once (409 Conflict). Spelter does not force",
            ),
        ];
        for (refusal, reason, field, expected) in cases {
            let (code, refusal) = refusal.split_once(' ').unwrap();
            let message = if code == "422" {
                format!("Forbidden: pod updates may not change fields other than `image`\n{echo}")
            } else {
                format!("admission webhook denied the request: {echo}")
            };
            let causes = match field {
                "" => json!([]),
                _ => json!([{"reason":reason,"field":field,"message":message}]),
            };
            let status = serde_json::from_value::<Status>(json!({
                "code":code.parse::<u16>()?,"reason":refusal,"message":message,
                "details":{"name":"once","group":"batch","kind":"Job","causes":causes}
            }))?;
            let text = classify(kube::Error::Api(Box::new(status))).to_string();
            assert!(text.contains(expected), "{text}");
            assert!(
                !text.contains("plain-env") && !text.contains("70000"),
                "{text}"
            );
        }
        let bare = json!({"code":400,"reason":"BadRequest","message":echo});
        let text = classify(kube::Error::Api(Box::new(serde_json::from_value(bare)?))).to_string();
        assert_eq!(text, "Kubernetes refused the request (400 BadRequest)");
        Ok(())
    }

    /// An admission policy's denial names no field: the refusal says which
    /// policy denied it and why, and never lists empty fields.
    #[test]
    fn a_policy_denial_says_which_policy_and_why() -> Result<()> {
        let denial = "ValidatingAdmissionPolicy 'freeze-owner' with binding 'freeze-owner' denied request: the owner annotation of shop is frozen";
        let manifest = Manifest::new(
            json!({"apiVersion":"v1","kind":"Namespace","metadata":{"name":"shop"}}),
        )?;
        for causes in [
            json!([{"reason":"FieldValueInvalid","field":"","message":denial}]),
            json!([]),
        ] {
            let status = serde_json::from_value::<Status>(json!({
                "code":422,"reason":"Invalid",
                "message":format!("namespaces \"shop\" is invalid: : {denial}"),
                "details":{"name":"shop","kind":"namespaces","causes":causes}
            }))?;
            let text = in_place(&manifest, &status, "Plan again").to_string();
            assert_eq!(
                text,
                format!(
                    "core/Namespace/-/shop: Kubernetes refused namespaces shop (422 Invalid): {denial}. Plan again"
                )
            );
            assert!(!text.contains("cannot change"), "{text}");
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
            check_admission(
                &manifest,
                crate::inspect::admission_fields(manifest.as_json()).as_ref(),
                &actual,
            )?;
            for path in ["image", "command/0", "args/0", "env/0/value"] {
                let mut changed = actual.clone();
                *changed
                    .pointer_mut(&format!("/spec/{field}/0/{path}"))
                    .unwrap() = json!("unexpected-value");
                let err = check_admission(
                    &manifest,
                    crate::inspect::admission_fields(manifest.as_json()).as_ref(),
                    &changed,
                )
                .unwrap_err()
                .to_string();
                assert!(err.contains(&format!("{field}.web.")), "{err}");
                assert!(!err.contains("unexpected-value"));
            }
            actual["spec"][field][0]["env"] = json!([
                {"name":"MODE","value":"dev"},
                {"name":"OTHER","valueFrom":{"secretKeyRef":{"name":"unexpected-value","key":"pass"}}}
            ]);
            let err = check_admission(
                &manifest,
                crate::inspect::admission_fields(manifest.as_json()).as_ref(),
                &actual,
            )
            .unwrap_err()
            .to_string();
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
        check_admission(
            &manifest,
            crate::inspect::admission_fields(manifest.as_json()).as_ref(),
            &actual,
        )?;
        actual["spec"]["ingress"][0]["ports"][0]["port"] = json!(81);
        assert!(
            check_admission(
                &manifest,
                crate::inspect::admission_fields(manifest.as_json()).as_ref(),
                &actual
            )
            .is_err()
        );
        let mut route = json!({"apiVersion":"networking.k8s.io/v1","kind":"Ingress",
            "metadata":{"name":"traffic"},"spec":{"rules":[{"host":"web.test"}]}});
        let manifest = Manifest::new(&route)?;
        route["spec"]["rules"][0]["host"] = json!("public.test");
        assert!(
            check_admission(
                &manifest,
                crate::inspect::admission_fields(manifest.as_json()).as_ref(),
                &route
            )
            .is_err()
        );
        Ok(())
    }
}
