//! Project requested Kubernetes access from the very manifests sent to the
//! API. Do not infer privileges from a role's name or a client type. Admission
//! webhooks, cluster roles bound by other owners and network reachability
//! outside this stack are not part of this report.
use serde_json::{Value, json};
use spelter::{Description, Inspection};

fn select(v: &Value, fields: &[&str]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|&key| v.get(key).map(|v| (key.into(), v.clone())))
            .collect(),
    )
}

fn artifact(d: &mut Description, path: String, reference: &Value) {
    if let Some((repo, digest)) = reference.as_str().and_then(|s| s.split_once("@sha256:"))
        && !repo.is_empty()
        && !repo.contains('@')
        && digest.len() == 64
        && digest
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
    {
        d.artifacts.insert(path, format!("sha256:{digest}"));
    } else {
        d.unpinned.push(path);
    }
}

const CONTAINERS: [&str; 3] = ["containers", "initContainers", "ephemeralContainers"];

fn pod_template(m: &Value) -> Option<&Value> {
    let spec = &m["spec"];
    match (m["apiVersion"].as_str()?, m["kind"].as_str()?) {
        ("v1", "Pod") => Some(m),
        ("v1", "PodTemplate") => Some(&m["template"]),
        ("v1", "ReplicationController") => Some(&spec["template"]),
        ("apps/v1", "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet")
        | ("batch/v1", "Job") => Some(&spec["template"]),
        ("batch/v1", "CronJob") => Some(&spec["jobTemplate"]["spec"]["template"]),
        _ => None,
    }
}

fn references(container: &Value) -> Vec<Value> {
    container["env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.get("valueFrom").is_some())
        .map(|item| select(item, &["name", "valueFrom"]))
        .collect()
}

// Preserve complete sets for authorization. Matching only elements by
// name hides new recipients or grants introduced by a different manager.
fn authorization(m: &Value) -> Option<Value> {
    match (m["apiVersion"].as_str()?, m["kind"].as_str()?) {
        ("rbac.authorization.k8s.io/v1", "Role" | "ClusterRole") => {
            if m["aggregationRule"].is_object() {
                // The controller computes rules from the aggregation rule.
                Some(select(m, &["aggregationRule"]))
            } else {
                Some(select(m, &["rules"]))
            }
        }
        ("rbac.authorization.k8s.io/v1", "RoleBinding" | "ClusterRoleBinding") => {
            let mut auth = select(m, &["roleRef", "subjects"]);
            if let Some(subjects) = auth.get_mut("subjects").and_then(Value::as_array_mut) {
                for s in subjects
                    .iter_mut()
                    .filter(|s| s.is_object() && s["apiGroup"].is_null())
                {
                    s["apiGroup"] = if s["kind"] == "ServiceAccount" {
                        json!("")
                    } else {
                        json!("rbac.authorization.k8s.io")
                    };
                }
            }
            Some(auth)
        }
        ("v1", "ServiceAccount") => Some(select(
            m,
            &[
                "automountServiceAccountToken",
                "imagePullSecrets",
                "secrets",
            ],
        )),
        _ => None,
    }
}

// Canonicalize protocol and direction defaults without dropping rules
// or peers. An empty egress list with an explicit Egress type denies all.
fn network_policy(spec: &Value) -> Value {
    if !spec.is_object() {
        return spec.clone();
    }
    let mut policy = spec.clone();
    if policy["podSelector"].is_null() {
        policy["podSelector"] = json!({});
    }
    for direction in ["ingress", "egress"] {
        let rules = policy[direction].as_array().cloned().unwrap_or_default();
        policy[direction] = Value::Array(
            rules
                .into_iter()
                .map(|mut rule| {
                    if let Some(ports) = rule.get_mut("ports").and_then(Value::as_array_mut) {
                        for port in ports
                            .iter_mut()
                            .filter(|p| p.is_object() && p["protocol"].is_null())
                        {
                            port["protocol"] = json!("TCP");
                        }
                    }
                    rule
                })
                .collect(),
        );
    }
    if policy["policyTypes"].as_array().is_none_or(Vec::is_empty) {
        policy["policyTypes"] = if policy["egress"] == json!([]) {
            json!(["Ingress"])
        } else {
            json!(["Ingress", "Egress"])
        };
    }
    policy
}

// Kubernetes defaults these fields on both dry runs and persisted objects.
// Hooks and probes can execute a command independently of the entry point.
fn handler_defaults(handler: &mut Value) {
    if handler["httpGet"].is_object() {
        let get = &mut handler["httpGet"];
        for (field, default) in [("path", "/"), ("scheme", "HTTP")] {
            if get[field].is_null() || get[field] == "" {
                get[field] = json!(default);
            }
        }
    }
    if handler["grpc"].is_object() && handler["grpc"]["service"].is_null() {
        handler["grpc"]["service"] = json!("");
    }
}

fn executable_fields(container: &Value) -> Value {
    let mut item = select(
        container,
        &[
            "image",
            "command",
            "args",
            "workingDir",
            "envFrom",
            "volumeMounts",
            "volumeDevices",
            "securityContext",
            "ports",
            "restartPolicy",
            "restartPolicyRules",
            "lifecycle",
            "startupProbe",
            "readinessProbe",
            "livenessProbe",
        ],
    );
    for port in item
        .get_mut("ports")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if port.is_object() && port["protocol"].is_null() {
            port["protocol"] = json!("TCP");
        }
    }
    for hook in ["postStart", "preStop"] {
        if let Some(handler) = item.get_mut("lifecycle").and_then(|v| v.get_mut(hook)) {
            handler_defaults(handler);
        }
    }
    for field in ["startupProbe", "readinessProbe", "livenessProbe"] {
        let Some(probe) = item.get_mut(field).filter(|v| v.is_object()) else {
            continue;
        };
        handler_defaults(probe);
        for (key, default) in [
            ("timeoutSeconds", 1),
            ("periodSeconds", 10),
            ("successThreshold", 1),
            ("failureThreshold", 3),
        ] {
            if probe[key].is_null() || probe[key] == 0 {
                probe[key] = json!(default);
            }
        }
        if probe["initialDelaySeconds"].is_null() {
            probe["initialDelaySeconds"] = json!(0);
        }
    }
    item
}

/// Drop empty lists and maps, and nulls, at every depth. The API server
/// writes an empty list or map as nothing at all, or as null where its
/// field is not optional, so a program that declares one and an object
/// that has none are the same.
fn pruned(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, pruned(value)))
                .filter(|(_, value)| !is_empty(value))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(pruned).collect()),
        other => other,
    }
}

fn is_empty(value: &Value) -> bool {
    value.is_null()
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(|map| map.is_empty())
}

/// The volume the ServiceAccount admission plugin gives a pod whose token
/// is mounted, as Kubernetes 1.36 writes it, and its mount in each
/// container. See
/// <https://kubernetes.io/docs/reference/access-authn-authz/service-accounts-admin/#serviceaccount-admission-controller>.
fn token_volume() -> Value {
    json!({"projected":{"defaultMode":420,"sources":[
        {"serviceAccountToken":{"expirationSeconds":3607,"path":"token"}},
        {"configMap":{"items":[{"key":"ca.crt","path":"ca.crt"}],"name":"kube-root-ca.crt"}},
        {"downwardAPI":{"items":[{"fieldRef":{"apiVersion":"v1","fieldPath":"metadata.namespace"},
            "path":"namespace"}]}}]}})
}

/// The admitted projection of a pod without what Kubernetes' own
/// ServiceAccount admission plugin adds to it, when the program's
/// projection `declared` did not turn that off: the token volume, exactly
/// as the plugin writes it, and its read-only mount in each container. A
/// pod template is not admitted this way: its pods are.
pub(crate) fn without_token(manifest: &Value, declared: Option<&Value>, admitted: &mut Value) {
    if manifest["apiVersion"] != "v1"
        || manifest["kind"] != "Pod"
        || manifest["spec"]["automountServiceAccountToken"] == false
    {
        return;
    }
    let Some(volumes) = admitted["volumes"].as_object() else {
        return;
    };
    let injected: Vec<String> = volumes
        .iter()
        .filter(|(name, source)| {
            name.starts_with("kube-api-access-")
                && declared.is_none_or(|declared| declared["volumes"].get(name.as_str()).is_none())
                && {
                    let mut expected = token_volume();
                    expected["name"] = json!(name);
                    pruned((*source).clone()) == pruned(expected)
                }
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in &injected {
        if let Some(volumes) = admitted.get_mut("volumes").and_then(Value::as_object_mut) {
            volumes.remove(name);
        }
        let mount = json!({"mountPath":"/var/run/secrets/kubernetes.io/serviceaccount",
            "name": name, "readOnly": true});
        for field in CONTAINERS {
            let containers = admitted.get_mut(field).and_then(Value::as_object_mut);
            for (_, container) in containers.into_iter().flatten() {
                if let Some(mounts) = container["volumeMounts"].as_array_mut() {
                    mounts.retain(|item| *item != mount);
                }
            }
        }
    }
    *admitted = pruned(admitted.clone());
}

// Compare the entry point as well as its authority. A webhook that changes
// executable code without changing a single grant still changes who has it.
// This projection is for admission and drift. Image and command updates
// belong in the plan's inputs, not in the runtime permissions allowlist.
pub(crate) fn admission_fields(m: &Value) -> Option<Value> {
    projection(m).map(pruned)
}

fn projection(m: &Value) -> Option<Value> {
    if let Some(auth) = authorization(m) {
        return Some(auth);
    }
    if m["apiVersion"] == "v1" && m["kind"] == "ConfigMap" {
        // A consumer can mount the entire map. Extra keys change the
        // program's configuration even when all requested keys match.
        let mut contents = json!({"immutable": m["immutable"].as_bool().unwrap_or(false)});
        for key in ["data", "binaryData"] {
            if m[key].as_object().is_some_and(|fields| !fields.is_empty()) {
                contents[key] = m[key].clone();
            }
        }
        return Some(contents);
    }
    if m["apiVersion"] == "networking.k8s.io/v1" {
        match m["kind"].as_str()? {
            "Ingress" => return Some(m["spec"].clone()),
            "NetworkPolicy" => return Some(network_policy(&m["spec"])),
            _ => {}
        }
    }
    if m["apiVersion"] == "v1" && m["kind"] == "Service" {
        // A server-allocated ClusterIP or node port is not a request for
        // new exposure. A changed type, selector or port set is.
        let spec = &m["spec"];
        let mut service = select(
            spec,
            &[
                "selector",
                "externalIPs",
                "externalName",
                "loadBalancerIP",
                "loadBalancerClass",
                "loadBalancerSourceRanges",
            ],
        );
        service["type"] = json!(spec["type"].as_str().unwrap_or("ClusterIP"));
        let ports = spec["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                let mut item = select(p, &["name", "port", "appProtocol"]);
                item["targetPort"] = p.get("targetPort").unwrap_or(&p["port"]).clone();
                item["protocol"] = json!(p["protocol"].as_str().unwrap_or("TCP"));
                item
            })
            .collect();
        service["ports"] = Value::Array(ports);
        return Some(service);
    }
    let spec = &pod_template(m)?["spec"];
    let mut routes = select(
        spec,
        &[
            "imagePullSecrets",
            "automountServiceAccountToken",
            "hostNetwork",
            "hostPID",
            "hostIPC",
            "hostUsers",
            "shareProcessNamespace",
            "runtimeClassName",
        ],
    );
    routes["enableServiceLinks"] = json!(spec["enableServiceLinks"].as_bool().unwrap_or(true));
    if spec["securityContext"]
        .as_object()
        .is_some_and(|s| !s.is_empty())
    {
        routes["securityContext"] = spec["securityContext"].clone();
    }
    let account = spec["serviceAccountName"]
        .as_str()
        .or_else(|| spec["serviceAccount"].as_str())
        .unwrap_or("default");
    routes["account"] = json!(account);
    // Keep diagnostic paths keyed by name, and separately retain startup
    // order. Sorting init containers by name would mask a changed sequence.
    if let Some(init) = spec["initContainers"].as_array() {
        routes["initOrder"] = init.iter().map(|c| c["name"].clone()).collect();
    }
    for field in CONTAINERS {
        for container in spec[field].as_array().into_iter().flatten() {
            let name = container["name"].as_str()?;
            let mut item = executable_fields(container);
            // Order matters for $(NAME) expansion, and literal variables can
            // also select the command, service, or credential to use.
            let mut env = Vec::new();
            for mut var in container["env"].as_array().into_iter().flatten().cloned() {
                if var["valueFrom"].is_null() && var["value"].is_null() {
                    var["value"] = json!("");
                } else if var["valueFrom"]["fieldRef"].is_object()
                    && var["valueFrom"]["fieldRef"]["apiVersion"].is_null()
                {
                    var["valueFrom"]["fieldRef"]["apiVersion"] = json!("v1");
                }
                env.push(var);
            }
            item["env"] = Value::Array(env);
            routes[field][name] = item;
        }
    }
    for volume in spec["volumes"].as_array().into_iter().flatten() {
        let name = volume["name"].as_str()?;
        let mut source = volume.clone();
        for kind in ["secret", "projected", "configMap", "downwardAPI"] {
            if let Some(map) = source.get_mut(kind).and_then(Value::as_object_mut) {
                map.entry("defaultMode").or_insert(json!(0o644));
            }
        }
        routes["volumes"][name] = source;
    }
    Some(routes)
}

fn pod(template: &Value, description: &mut Description) -> Value {
    let spec = &template["spec"];
    let mut access = select(
        spec,
        &[
            "serviceAccountName",
            "serviceAccount",
            "automountServiceAccountToken",
            "securityContext",
            "volumes",
            "imagePullSecrets",
            "hostNetwork",
            "hostIPC",
            "hostPID",
            "hostUsers",
            "shareProcessNamespace",
            "runtimeClassName",
            "resourceClaims",
            "nodeName",
            "nodeSelector",
            "tolerations",
            "affinity",
        ],
    );
    for field in CONTAINERS {
        let Some(containers) = spec[field].as_array() else {
            continue;
        };
        for (i, c) in containers.iter().enumerate() {
            artifact(description, format!("{field}[{i}].image"), &c["image"]);
        }
        let projected = containers
            .iter()
            .map(|container| {
                let mut item = select(
                    container,
                    &[
                        "name",
                        "securityContext",
                        "volumeMounts",
                        "volumeDevices",
                        "ports",
                        "envFrom",
                        "resources",
                    ],
                );
                // CPU and memory tuning do not change resource claims.
                if let Some(resources) = container.get("resources") {
                    item["resources"] = select(resources, &["claims"]);
                }
                let sources = references(container);
                if !sources.is_empty() {
                    item["env"] = Value::Array(sources);
                }
                item
            })
            .collect();
        access[field] = Value::Array(projected);
    }
    for (i, volume) in spec["volumes"].as_array().into_iter().flatten().enumerate() {
        if let Some(image) = volume.get("image") {
            artifact(
                description,
                format!("volumes[{i}].image"),
                &image["reference"],
            );
        }
    }
    access["metadata"] = select(&template["metadata"], &["labels", "annotations"]);
    if let Some(annotations) = access["metadata"]["annotations"].as_object_mut() {
        annotations.remove("spelter.run/config");
    }
    access
}

pub(crate) fn object(request: &Inspection<'_>) -> Description {
    let m = &request.props["manifest"];
    let kind = m["kind"].as_str().unwrap_or("Object");
    let api = m["apiVersion"].as_str().unwrap_or_default();
    let name = m["metadata"]["name"].as_str().unwrap_or("?");
    let mut description = Description::default();
    let mut access = match (api, kind) {
        ("v1", "Service") | ("networking.k8s.io/v1", "NetworkPolicy" | "Ingress") => {
            Some(select(m, &["spec"]))
        }
        ("v1", "Namespace" | "ConfigMap") => Some(json!({})),
        _ => authorization(m)
            .or_else(|| pod_template(m).map(|template| pod(template, &mut description))),
    };
    let metadata = select(&m["metadata"], &["labels", "annotations"]);
    if let Some(policy) = &mut access
        && metadata != json!({})
    {
        policy["objectMetadata"] = metadata;
    }
    Description {
        label: Some(format!("{kind} {name}")),
        access,
        ..description
    }
}

pub(crate) fn image(request: &Inspection<'_>) -> Description {
    let mut d = Description::bindings_only();
    if let Some(digest) = request.props["executable"]["digest"].as_str() {
        d.artifacts.insert("executable".into(), digest.into());
    }
    if let Some((_, digest)) = request.props["reference"]
        .as_str()
        .and_then(|r| r.split_once('@'))
    {
        d.artifacts.insert("image".into(), digest.into());
    } else {
        d.unpinned.push("image".into());
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// Finding 17 of the guarantee review: a bare pod with the service
    /// account's token, and one that declares empty lists, deploy. What
    /// the ServiceAccount plugin adds, exactly, is Kubernetes' own; a
    /// changed copy of it, or a pod that turned the token off, is not.
    fn a_bare_pod_is_what_kubernetes_admits() {
        let pod = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"runner"},
            "spec":{"containers":[{"name":"c","image":"alpine","volumeMounts":[]}],"volumes":[]}});
        let mut live = pod.clone();
        let mut volume = token_volume();
        volume["name"] = json!("kube-api-access-2l5q7");
        live["spec"]["volumes"] = json!([volume]);
        live["spec"]["containers"][0]["volumeMounts"] = json!([{"mountPath":
            "/var/run/secrets/kubernetes.io/serviceaccount","name":"kube-api-access-2l5q7","readOnly":true}]);
        let declared = admission_fields(&pod);
        let admitted = |live: &Value, pod: &Value| {
            let mut admitted = admission_fields(live).unwrap();
            without_token(pod, declared.as_ref(), &mut admitted);
            admitted
        };
        assert_eq!(declared, Some(admitted(&live, &pod)));
        let mut writable = live.clone();
        writable["spec"]["containers"][0]["volumeMounts"][0]["readOnly"] = json!(false);
        assert_ne!(declared, Some(admitted(&writable, &pod)));
        let mut off = pod.clone();
        off["spec"]["automountServiceAccountToken"] = json!(false);
        assert_ne!(admission_fields(&off), Some(admitted(&live, &off)));
        // An empty list the server drops is the same as none.
        let role = json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole",
            "metadata":{"name":"reader"},"rules":[]});
        let mut stored = role.clone();
        stored.as_object_mut().unwrap().remove("rules");
        assert_eq!(admission_fields(&role), admission_fields(&stored));
        // Or as null, where the field is not optional.
        stored["rules"] = Value::Null;
        assert_eq!(admission_fields(&role), admission_fields(&stored));
    }

    #[test]
    fn admission_normalizes_defaults_but_preserves_commands_and_order() {
        let pod = json!({
            "apiVersion":"v1","kind":"Pod","spec":{
                "initContainers":[{"name":"prepare"},{"name":"commit"}],
                "containers":[{
                    "name":"api",
                    "ports":[{"name":"http","containerPort":8080}],
                    "readinessProbe":{"httpGet":{"port":"http"}},
                    "startupProbe":{"exec":{"command":["ready"]}},
                    "lifecycle":{"preStop":{"httpGet":{"port":"http"}}}
                }]
            }
        });
        let expected = admission_fields(&pod);
        assert!(expected.is_some());
        let mut defaulted = pod.clone();
        let c = &mut defaulted["spec"]["containers"][0];
        c["ports"][0]["protocol"] = json!("TCP");
        c["readinessProbe"] = json!({
            "httpGet":{"port":"http","path":"/","scheme":"HTTP"},
            "periodSeconds":10,"timeoutSeconds":1,"successThreshold":1,"failureThreshold":3
        });
        c["lifecycle"]["preStop"]["httpGet"]["path"] = json!("/");
        assert_eq!(expected, admission_fields(&defaulted));
        for (path, value) in [
            ("/readinessProbe/httpGet/port", json!(8081)),
            ("/startupProbe/exec/command/0", json!("changed")),
            ("/lifecycle/preStop/httpGet/path", json!("/other")),
            ("/ports/0/containerPort", json!(8081)),
        ] {
            let mut mutated = defaulted.clone();
            *mutated["spec"]["containers"][0].pointer_mut(path).unwrap() = value;
            assert_ne!(expected, admission_fields(&mutated), "{path}");
        }
        defaulted["spec"]["initContainers"]
            .as_array_mut()
            .unwrap()
            .reverse();
        assert_ne!(expected, admission_fields(&defaulted));
    }
}
