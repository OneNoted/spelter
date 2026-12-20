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
    Apply, AsRecorded, Delete, Error, Evidence, Forecast, Found, Identity, Mark, Marks, Observe,
    Planning, Provider, Result, Verdict, bail, judge,
};
use tokio::time::{Instant, sleep};

use crate::cascade::{Graph, Root};
use crate::{
    Kubernetes, Manifest, ObjectAttrs,
    manifest::{OWNER, ObjectKind, STACK},
    rollout::{Restarts, deployment, rolling_deployment},
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ManagedFieldsEntry;

pub(crate) const SECRETS: &str = "spelter.run/secrets";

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

// Live objects include server defaults and controller updates such as status.
// https://kubernetes.io/docs/reference/using-api/api-concepts/#make-a-dry-run-request
// https://kubernetes.io/docs/concepts/overview/working-with-objects/kubernetes-objects/#object-spec-and-status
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

// Server-side apply names each contested field and its manager.
// https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apimachinery/pkg/util/managedfields/internal/conflict.go#L32-L42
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
    let mut after = manifest.as_json()["spec"].clone();
    let (Some(before), Some(after)) = (before.as_object_mut(), after.as_object_mut()) else {
        return false;
    };
    before.remove("podManagementPolicy") != after.remove("podManagementPolicy") && before == after
}

fn recreatable(manifest: &Manifest, live: &Value, cause: &StatusCause) -> bool {
    let field = cause.field.as_str();
    match (
        manifest.group_version().0,
        manifest.kind(),
        cause.reason.as_str(),
    ) {
        // Changing an assigned ClusterIP can fail at spec.clusterIPs[0].
        // https://github.com/kubernetes/kubernetes/blob/v1.36.0/pkg/apis/core/validation/validation.go#L9212-L9235
        ("", "Service", "FieldValueInvalid") => {
            live["spec"]["type"] == "ClusterIP"
                && (field == "spec.clusterIP" || field.starts_with("spec.clusterIPs["))
        }
        // Deployment selectors are immutable.
        // https://github.com/kubernetes/kubernetes/blob/v1.36.0/pkg/apis/apps/validation/validation.go#L703-L714
        ("apps", "Deployment", "FieldValueInvalid") => field == "spec.selector",
        // Suspended Jobs that allow resource updates can report spec.template.spec instead of spec.template.
        // https://github.com/kubernetes/kubernetes/blob/v1.36.0/pkg/apis/batch/validation/validation.go#L663-L674
        ("batch", "Job", "FieldValueInvalid") => {
            (field == "spec.template" || field.starts_with("spec.template."))
                && ["Complete", "Failed"]
                    .iter()
                    .any(|kind| condition(&live["status"], kind, "True").is_some())
        }
        // Immutable ConfigMaps forbid changing either data map or clearing immutable.
        // https://github.com/kubernetes/kubernetes/blob/v1.36.0/pkg/apis/core/validation/validation.go#L7902-L7913
        ("", "ConfigMap", "FieldValueForbidden") => {
            matches!(field, "data" | "binaryData" | "immutable")
        }
        // Neither binding kind permits a roleRef change.
        // https://github.com/kubernetes/kubernetes/blob/v1.36.0/pkg/apis/rbac/validation/validation.go#L162-L168
        // https://github.com/kubernetes/kubernetes/blob/v1.36.0/pkg/apis/rbac/validation/validation.go#L206-L212
        (
            "rbac.authorization.k8s.io",
            "RoleBinding" | "ClusterRoleBinding",
            "FieldValueInvalid",
        ) => field == "roleRef",
        _ => false,
    }
}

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

async fn refused(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    owner: Owner<'_>,
    status: &Status,
) -> Result<Error> {
    const ADVICE: &str = "Kubernetes takes that only in a new object, and Spelter recreates one \
         only where nothing it holds is lost. Declare a new object beside it, or delete it \
         yourself if what it holds can go, and deploy again";
    let fields = status.details.iter().flat_map(|details| &details.causes);
    if fields.clone().all(|cause| cause.field.is_empty()) {
        return Ok(classify(kube::Error::Api(Box::new(status.clone()))));
    }
    Ok(
        match try_create(api, owner.instance, manifest.desired(owner)).await? {
            // Validation and admission precede the storage check for a duplicate name.
            // https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apiserver/pkg/registry/generic/registry/store.go#L509-L539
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

// Validation errors and webhook denials can echo submitted values.
// https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apimachinery/pkg/util/validation/field/errors.go#L109-L142
// https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apiserver/pkg/admission/plugin/webhook/errors/statuserror.go#L45-L50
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

pub(crate) fn withheld(error: kube::Error) -> Error {
    let kube::Error::Api(mut status) = error else {
        return classify(error);
    };
    status.message.clear();
    if let Some(details) = &mut status.details {
        details.causes.clear();
    }
    classify(kube::Error::Api(status))
}

fn in_place(manifest: &Manifest, status: &Status, advice: &str) -> Error {
    let fields = status
        .details
        .iter()
        .flat_map(|details| &details.causes)
        .map(|cause| cause.field.as_str())
        .filter(|field| !field.is_empty())
        .collect::<Vec<_>>();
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

/// Deployment status can lag behind the spec until the controller observes its generation.
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/kubectl/pkg/polymorphichelpers/rollout_status.go#L67-L87>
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

pub(crate) const WRITES: Marks = Marks {
    id: false,
    ..Marks::ALL
};

pub(crate) fn stack_mark(annotation: Option<&str>) -> Mark {
    let (stack, stage) = match annotation.map(|value| value.rsplit_once('/').ok_or(value)) {
        Some(Ok((stack, stage))) => (Some(stack), Some(stage)),
        Some(Err(stack)) => (Some(stack), None),
        None => (None, None),
    };
    Mark {
        stack: stack.map(str::to_owned),
        stage: stage.map(str::to_owned),
        ..Mark::default()
    }
}

pub(crate) fn annotated(object: &DynamicObject, uid: Option<&str>) -> Evidence {
    let annotations = object.annotations();
    let stack = annotations.get(STACK).map(String::as_str);
    let instance = annotations.get(OWNER);
    Evidence {
        mark: Mark {
            instance: instance.cloned(),
            written_by_spelter: stack.is_some()
                && instance.is_some_and(|instance| written_by(object, instance)),
            ..stack_mark(stack)
        },
        writes: WRITES,
        recorded: match uid {
            None => AsRecorded::Unknown,
            Some(uid) if object.metadata.uid.as_deref() == Some(uid) => AsRecorded::Same,
            Some(_) => AsRecorded::Different,
        },
        ..Evidence::default()
    }
}

pub(crate) fn evidence(
    manifest: &Manifest,
    object: &DynamicObject,
    attrs: Option<&ObjectAttrs>,
) -> Evidence {
    let evidence = annotated(object, attrs.map(|attrs| attrs.uid.as_str()));
    let namespace = manifest.kind() == "Namespace" && manifest.group_version().0.is_empty();
    Evidence {
        never_taken: (namespace && !evidence.mark.written_by_spelter).then(|| {
            format!(
                "whoever made namespace {}: a namespace takes everything in it with it, so \
                 Spelter takes over only one it wrote",
                manifest.name()
            )
        }),
        ..evidence
    }
}

pub(crate) fn verdict(
    manifest: &Manifest,
    object: &DynamicObject,
    identity: Identity<'_>,
    attrs: Option<&ObjectAttrs>,
) -> Verdict {
    judge(
        &evidence(manifest, object, attrs),
        identity,
        attrs.is_some(),
        None,
    )
}

/// An update can supply managed fields. The writer takes ownership of added or
/// changed fields, while unchanged annotations can retain their previous manager.
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apimachinery/pkg/util/managedfields/internal/fieldmanager.go#L95-L125>
/// <https://github.com/kubernetes-sigs/structured-merge-diff/blob/v6.3.0/merge/update.go#L162-L179>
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

/// On create, the server records field paths before mutating admission. A dry run returns
/// the final values, including any changes admission made to those paths.
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apiserver/pkg/endpoints/handlers/create.go#L193-L210>
/// <https://kubernetes.io/docs/reference/using-api/api-concepts/#make-a-dry-run-request>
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
        // Pairing by position assumes admission left the list in order. A JSON patch can move items.
        // https://kubernetes.io/docs/reference/access-authn-authz/extensible-admission-controllers/#response
        // https://www.rfc-editor.org/rfc/rfc6902.html#section-4.4
        (Value::Array(declared), Value::Array(server)) if declared.len() == server.len() => {
            for (mine, theirs) in declared.iter_mut().zip(server) {
                fill(mine, theirs);
            }
        }
        _ => {}
    }
}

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
    let digest = if !admitted {
        crate::sha(&serde_json::to_vec(&(
            "admission changed",
            data,
            crate::inspect::admission_fields(&live),
        ))?)
    } else if secrets.is_some() && secrets != rolled {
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
        ready: readiness(manifest, object).unwrap_or(false),
    })
}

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

/// A [CRD](https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/validation/validation.go#L75-L83) is named `plural.group`.
/// An [APIService](https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/kube-aggregator/pkg/apis/apiregistration/validation/validation.go#L32-L46) is named `version.group`.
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

// Update and Apply are distinct managers even when their names match.
// https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apimachinery/pkg/util/managedfields/internal/managedfields.go#L133-L154
async fn finish_create(
    api: &Api<DynamicObject>,
    manifest: &Manifest,
    identity: Identity<'_>,
    mut object: DynamicObject,
) -> Result<DynamicObject> {
    let manager = format!("spelter-{}", identity.instance);
    let uid = object.metadata.uid.clone();
    for _ in 0..8 {
        if object.metadata.uid != uid || verdict(manifest, &object, identity, None) != Verdict::Ours
        {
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
        // The scale subresource transfers only replicas. Leave the inherited count unowned by the stack.
        // https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apimachinery/pkg/util/managedfields/scalehandler.go#L148-L161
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
            // The CRD naming controller can update status before this patch lands.
            // https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/apiextensions-apiserver/pkg/controller/status/naming_controller.go#L269-L279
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

/// The API server does not honour `propagationPolicy: Orphan` on a
/// definition's deletion, and the garbage collector acts on the `orphan`
/// finalizer whoever set it. See
/// <https://kubernetes.io/docs/concepts/architecture/garbage-collection/#orphaned-dependents>.
pub(crate) async fn orphaning(
    api: &Api<DynamicObject>,
    object: &DynamicObject,
) -> Result<DynamicObject> {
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

pub(crate) async fn delete_revision(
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
        let secret = object
            .types
            .as_ref()
            .is_some_and(|t| (t.api_version.as_str(), t.kind.as_str()) == ("v1", "Secret"));
        match api.delete(&object.name_any(), &params).await {
            Ok(_) => return Ok(()),
            Err(kube::Error::Api(status)) if status.code == 404 => return Ok(()),
            Err(error @ kube::Error::Api(_)) if secret => return Err(withheld(error)),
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
        identity: Identity<'_>,
        secrets: Option<&str>,
        restarts: Option<&Restarts>,
    ) -> Result<ObjectAttrs> {
        let owner = identity.instance;
        let start = Instant::now();
        let uid = object.metadata.uid.clone();
        loop {
            if object.metadata.uid != uid
                || verdict(manifest, &object, identity, None) != Verdict::Ours
                || (object.metadata.deletion_timestamp.is_some() && ttl(manifest).is_none())
            {
                return Err(Error::conflict(format!(
                    "{} changed owner during rollout",
                    manifest.key()
                )));
            }
            let ready = match readiness(manifest, &object) {
                Err(_) if manifest.kind() == "Job" && manifest.group_version().0 == "batch" => {
                    let failed = condition(&object.data["status"], "Failed", "True");
                    let reason = failed
                        .and_then(|c| c["reason"].as_str())
                        .unwrap_or("Failed");
                    return Err(self.failed_job(manifest, &object, reason).await);
                }
                ready => ready,
            };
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

    /// Deletion can cascade through [namespaces](https://kubernetes.io/docs/tasks/administer-cluster/namespaces/#deleting-a-namespace),
    /// [CRDs](https://kubernetes.io/docs/tasks/extend-kubernetes/custom-resources/custom-resource-definitions/#delete-a-customresourcedefinition) and [owner references](https://kubernetes.io/docs/concepts/overview/working-with-objects/owners-dependents/#owner-references-in-object-specifications).
    /// [StatefulSet retention](https://kubernetes.io/docs/concepts/workloads/controllers/statefulset/#persistentvolumeclaim-retention) and [volume reclamation](https://kubernetes.io/docs/concepts/storage/persistent-volumes/#reclaiming)
    /// determine which claims and volumes go too.
    async fn contents(&self, request: Delete<'_, R>) -> Result<spelter::Contents> {
        self.contents_of(
            request.props,
            request.identity,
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
            holder: verdict(manifest, &object, req.identity, req.attrs).into(),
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
            && verdict(manifest, current, req.identity, Some(prior.attrs)) != Verdict::Ours
        {
            return Err(Error::conflict(format!(
                "{} changed ownership or UID",
                manifest.key()
            )));
        }
        // A planned namespace is not created by dry-run.
        // https://kubernetes.io/docs/reference/using-api/api-concepts/#dry-run
        let waiting_for_ns = current.is_none()
            && manifest
                .namespace()
                .is_some_and(|ns| props.after.iter().any(|dep| dep == ns));
        let replacing = !req.adopting
            && req.prior.is_none()
            && current.as_ref().is_some_and(|object| {
                object
                    .annotations()
                    .get(OWNER)
                    .is_some_and(|owner| owner != req.identity.instance)
            });
        let manager = match &current {
            Some(object) if req.adopting => match verdict(manifest, object, req.identity, None) {
                Verdict::Generation(earlier) => earlier,
                _ => req.identity.instance.to_owned(),
            },
            _ => req.identity.instance.to_owned(),
        };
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
            match submitted {
                Ok(after) => dry = Some(after),
                Err(status) => {
                    let live = serde_json::to_value(&current)?;
                    let causes: Vec<_> = status.details.iter().flat_map(|d| &d.causes).collect();
                    if let Some(prior) = req.prior
                        && !causes.is_empty()
                        && changes_only_pod_management(&prior.props.manifest, manifest)
                        && causes.iter().all(|cause| {
                            cause.field == "spec" && cause.reason == "FieldValueForbidden"
                        })
                    {
                        let claims = if live["spec"]["persistentVolumeClaimRetentionPolicy"]["whenDeleted"]
                            == "Delete"
                        {
                            "Set whenDeleted to Retain in the deploy that adds .destroy(), or its claims and their data go with it."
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
                        return Ok(
                            Forecast::<R>::replace_delete_first().know(|out| &out.name, &name)
                        );
                    }
                    if let Some(prior) = req.prior
                        && (manifest.group_version().0, manifest.kind()) == ("apps", "StatefulSet")
                        && prior.props.manifest.as_json()["spec"]["volumeClaimTemplates"]
                            != manifest.as_json()["spec"]["volumeClaimTemplates"]
                        && causes.iter().any(|cause| {
                            cause.field == "spec" && cause.reason == "FieldValueForbidden"
                        })
                    {
                        return Err(Error::conflict(format!(
                            "{} cannot change volumeClaimTemplates in place. Replacing the StatefulSet can detach or delete existing claims and their data. Declare a new StatefulSet and move the data before removing this one",
                            manifest.key()
                        )));
                    }
                    return Err(refused(&api, manifest, req.identity.into(), &status).await?);
                }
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
            let evidence = evidence(manifest, object, req.attrs);
            let verdict = judge(&evidence, req.identity, req.attrs.is_some(), None);
            let adopting = req.adopting
                && evidence.recorded == AsRecorded::Same
                && matches!(verdict, Verdict::Foreign | Verdict::Generation(_));
            if !adopting && verdict != Verdict::Ours {
                return Err(Error::conflict(format!(
                    "{} changed ownership or UID",
                    manifest.key()
                )));
            }
            if adopting && let Verdict::Generation(earlier) = &verdict {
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
            self.release(manifest, left, true).await?;
        }
        let mut object = write(false).await?;
        let count = left.iter().flat_map(|(_, sets)| sets);
        let count: i32 = count.filter_map(|set| set.spec.as_ref()?.replicas).sum();
        if current.is_none() && count > 1 && manifest.as_json()["spec"]["replicas"].is_null() {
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
        let object = finish_create(&api, manifest, req.identity, object).await?;
        let attrs = self
            .wait_ready(
                &api,
                manifest,
                object,
                req.identity,
                secrets,
                restarts.as_ref(),
            )
            .await?;
        if rolling && left.is_some() {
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
        let handover =
            rolling_deployment(manifest) && req.reason == spelter::DeleteReason::MakingWay;
        if let Some(object) = existing(&api, manifest.name()).await? {
            if verdict(manifest, &object, req.identity, req.attrs) != Verdict::Ours {
                return Err(Error::conflict(format!(
                    "refusing to delete {} after an ownership or UID change",
                    manifest.key()
                )));
            }
            if object.metadata.deletion_timestamp.is_none() {
                let group = manifest.group_version().0;
                let root = Root::of(
                    group,
                    manifest.kind(),
                    &object.metadata,
                    &object.data,
                    handover,
                );
                let graph = Graph::read(self, &root, false).await?;
                let deletion = graph.deletion(root);
                deletion.ready(self, &object).await?;
                deletion.run(self, &graph, &api, &object).await?;
            }
            let (api, uid) = (&api, &object.metadata.uid);
            self.until("its deletion. Check finalizers", manifest, || async move {
                let remaining = existing(api, manifest.name()).await?;
                Ok(remaining.is_none_or(|left| left.metadata.uid != *uid))
            })
            .await?;
        }
        if deployment(manifest) && !handover {
            let left = self.left_behind(manifest, req.identity.into()).await?;
            self.release(manifest, &left, true).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod admission {
    use super::*;

    #[test]
    fn a_refusal_about_a_secret_never_repeats_what_the_server_said() {
        let status: Status = serde_json::from_value(json!({
            "status": "Failure", "code": 422, "reason": "Invalid",
            "message": "ValidatingAdmissionPolicy 'no-weak' denied request: token hunter2 is weak",
            "details": {"name": "token", "kind": "secrets", "causes": [{
                "reason": "FieldValueTooLong", "field": "data[token]",
                "message": "Too long: hunter2 must be no more than 8 bytes"}]}
        }))
        .unwrap();
        let shown = classify(kube::Error::Api(Box::new(status.clone()))).to_string();
        assert!(shown.contains("hunter2"), "{shown}");
        let error = withheld(kube::Error::Api(Box::new(status)));
        let shown = error.to_string();
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("secrets token (422 Invalid)"), "{shown}");
        assert_eq!(error.kind(), spelter::ErrorKind::Invalid);
    }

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
