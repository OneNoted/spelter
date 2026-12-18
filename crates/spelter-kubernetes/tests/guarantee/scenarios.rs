//! The scenarios: a wide spread of programs and of what people make by
//! hand around them, each run once.

use serde_json::{Value, json};

use crate::{Decl, Op, Pol, Scenario, Step};

pub const ALPINE: &str = "docker.io/library/alpine:3.23";
const IDLE: &str = "trap 'exit 0' TERM; while :; do sleep 0.1; done";

fn labels(tag: &str) -> Value {
    json!({ "review-scenario": tag })
}

fn release_fields(api: &str) -> Value {
    json!({"metadata":{"managedFields":[{"manager":"fixture","operation":"Update","apiVersion":api,
        "fieldsType":"FieldsV1","fieldsV1":{"f:metadata":{"f:labels":{"f:review-scenario":{}}}}}]}})
}

fn meta(tag: &str, name: &str, ns: Option<&str>, owners: Value) -> Value {
    let mut m = json!({"name": name, "labels": labels(tag)});
    if let Some(ns) = ns {
        m["namespace"] = json!(ns);
    }
    if !owners.is_null() {
        m["ownerReferences"] = owners;
    }
    m
}

/// One owner reference, its UID read when the step runs.
pub fn owner(
    api_version: &str,
    kind: &str,
    resource: &str,
    ns: &str,
    name: &str,
    controller: bool,
) -> Value {
    let mut r = json!({"apiVersion": api_version, "kind": kind, "name": name,
        "uid": format!("$uid:{resource}:{ns}:{name}")});
    if controller {
        r["controller"] = json!(true);
        r["blockOwnerDeletion"] = json!(true);
    }
    r
}

fn owners(list: Vec<Value>) -> Value {
    if list.is_empty() {
        Value::Null
    } else {
        Value::Array(list)
    }
}

fn namespace(tag: &str, name: &str) -> Value {
    json!({"apiVersion":"v1","kind":"Namespace","metadata": meta(tag, name, None, Value::Null)})
}

fn cm(tag: &str, name: &str, ns: Option<&str>, own: Vec<Value>) -> Value {
    json!({"apiVersion":"v1","kind":"ConfigMap","metadata": meta(tag, name, ns, owners(own)),"data":{"a":"b"}})
}

fn secret(tag: &str, name: &str, ns: &str, own: Vec<Value>) -> Value {
    json!({"apiVersion":"v1","kind":"Secret","metadata": meta(tag, name, Some(ns), owners(own)),
        "stringData":{"password":"only-copy"}})
}

fn pvc(tag: &str, name: &str, ns: Option<&str>, own: Vec<Value>) -> Value {
    json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata": meta(tag, name, ns, owners(own)),
        "spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}})
}

fn container(volumes: &[&str]) -> Value {
    let mounts: Vec<Value> = volumes
        .iter()
        .map(|v| json!({"name": v, "mountPath": format!("/{v}")}))
        .collect();
    let mut c = json!({"name":"c","image":ALPINE,"command":["sh","-c",IDLE]});
    if !mounts.is_empty() {
        c["volumeMounts"] = json!(mounts);
    }
    c
}

fn scratch() -> Value {
    json!({"name":"scratch","ephemeral":{"volumeClaimTemplate":{"spec":{
        "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}}})
}

fn deployment(tag: &str, name: &str, ephemeral: bool, selector: &str) -> Value {
    let l = json!({"app": name, "tier": selector});
    let volumes: Vec<Value> = if ephemeral { vec![scratch()] } else { vec![] };
    let mounts: &[&str] = if ephemeral { &["scratch"] } else { &[] };
    json!({"apiVersion":"apps/v1","kind":"Deployment","metadata": meta(tag, name, None, Value::Null),
        "spec":{"replicas":1,"selector":{"matchLabels":l},
            "template":{"metadata":{"labels":l},"spec":{"terminationGracePeriodSeconds":0,
                "containers":[container(mounts)],"volumes":volumes}}}})
}

fn stateful_set(tag: &str, name: &str, replicas: u32, deleted: &str, scaled: &str) -> Value {
    let l = json!({"app": name});
    let mut files = container(&["files"]);
    files["image"] = json!(
        "docker.io/library/alpine@sha256:469c9ea410b9215eaee7976ba6c0639039b444be8e5d638f7abbada189971eb2"
    );
    json!({"apiVersion":"apps/v1","kind":"StatefulSet","metadata": meta(tag, name, None, Value::Null),
        "spec":{"replicas":replicas,"serviceName":name,"selector":{"matchLabels":l},
            "persistentVolumeClaimRetentionPolicy":{"whenDeleted":deleted,"whenScaled":scaled},
            "template":{"metadata":{"labels":l},"spec":{"terminationGracePeriodSeconds":0,
                "containers":[files]}},
            "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}})
}

fn pod(tag: &str, name: &str, ephemeral: bool) -> Value {
    let volumes: Vec<Value> = if ephemeral { vec![scratch()] } else { vec![] };
    let mounts: &[&str] = if ephemeral { &["scratch"] } else { &[] };
    json!({"apiVersion":"v1","kind":"Pod","metadata": meta(tag, name, None, Value::Null),
        "spec":{"terminationGracePeriodSeconds":0,"automountServiceAccountToken":false,"containers":[container(mounts)],"volumes":volumes}})
}

fn job(tag: &str, name: &str, word: &str) -> Value {
    json!({"apiVersion":"batch/v1","kind":"Job","metadata": meta(tag, name, None, Value::Null),
        "spec":{"backoffLimit":0,"template":{"spec":{"restartPolicy":"Never","terminationGracePeriodSeconds":0,
            "containers":[{"name":"c","image":ALPINE,"command":["echo",word]}]}}}})
}

fn group(tag: &str) -> String {
    format!("{tag}.review.example")
}

fn crd(tag: &str, kind: &str, plural: &str, scope: &str) -> Value {
    let g = group(tag);
    json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
        "metadata": meta(tag, &format!("{plural}.{g}"), None, Value::Null),
        "spec":{"group":g,"scope":scope,
            "names":{"plural":plural,"singular":kind.to_lowercase(),"kind":kind},
            "versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":
                {"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}})
}

fn cr(tag: &str, kind: &str, name: &str, ns: Option<&str>, own: Vec<Value>) -> Value {
    json!({"apiVersion": format!("{}/v1", group(tag)),"kind":kind,
        "metadata": meta(tag, name, ns, owners(own)),"spec":{"size":1}})
}

fn established(tag: &str, plural: &str) -> Step {
    Step::Established(format!("{plural}.{}", group(tag)))
}

fn obj(id: &str, ns: Option<&str>, json: Value, pol: Option<Pol>) -> Decl {
    Decl::Obj {
        id: id.into(),
        ns: ns.map(str::to_owned),
        json,
        pol,
        from: None,
    }
}

fn dedicated(name: &str, pol: Option<Pol>) -> Decl {
    Decl::Ns {
        name: name.into(),
        pol,
    }
}

struct Book {
    all: Vec<Scenario>,
}

impl Book {
    fn tag(&self) -> String {
        format!("g{:02}", self.all.len() + 1)
    }

    fn add(&mut self, name: impl Into<String>, setup: Vec<Step>, op: Op, expect: &'static str) {
        let tag = self.tag();
        self.all.push(Scenario {
            name: format!(
                "[{}] {}",
                match self.all.len() + 1 {
                    35..=37
                    | 87
                    | 90..=92
                    | 94
                    | 117..=119
                    | 121
                    | 134
                    | 139
                    | 143
                    | 144
                    | 152
                    | 165..=170
                    | 173..=177
                    | 187
                    | 193
                    | 194
                    | 197..=203 => "claims and volumes on writes",
                    114 | 153 | 161..=164 => "Job lifetime",
                    93 | 115 | 116 | 149..=151 | 154..=160 | 171 | 172 => "controller replacement",
                    85 | 97 | 140..=142 => "finalizers",
                    _ => "deletion and cascade",
                },
                name.into()
            ),
            tag,
            bound: None,
            check_files: false,
            setup,
            op,
            expect,
            deployer: None,
            linger: 0,
        });
    }
}

#[path = "review.rs"]
mod review;
#[path = "review6.rs"]
mod review6;
#[path = "scope.rs"]
mod scope;

fn word(pol: Option<Pol>) -> &'static str {
    match pol {
        Some(Pol::Destroy) => "with .destroy()",
        Some(Pol::Retain) => "retained",
        Some(Pol::Protect) => "protected",
        None => "no word",
    }
}

/// Makes a declared owner: its tag and its name.
type Root = fn(&str, &str) -> Value;
/// Makes an object by hand: its tag, name, namespace and owners.
type Leaf = fn(&str, &str, &str, Vec<Value>) -> Value;

pub fn all() -> Vec<Scenario> {
    let mut book = Book { all: Vec::new() };

    // 1. A dedicated namespace that a stage destroy deletes, with what
    // someone put in it or near it.
    for ns_pol in [None, Some(Pol::Destroy)] {
        // 1a. a loose Secret.
        let t = book.tag();
        let a = format!("{t}-a");
        let v1 = vec![
            dedicated(&a, ns_pol),
            obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
        ];
        book.add(
            format!("namespace {}: loose Secret", word(ns_pol)),
            vec![
                Step::Deploy(v1),
                Step::Create(secret(&t, "loose", &a, vec![])),
            ],
            Op::Destroy,
            "go",
        );
        // 1b. a bound claim made by hand.
        let t = book.tag();
        let a = format!("{t}-a");
        let v1 = vec![
            dedicated(&a, ns_pol),
            obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
        ];
        book.add(
            format!("namespace {}: bound claim made by hand", word(ns_pol)),
            vec![
                Step::Deploy(v1),
                Step::Create(pvc(&t, "files", Some(&a), vec![])),
                Step::Bind(a.clone(), "files".into()),
            ],
            Op::Destroy,
            if ns_pol.is_some() {
                "go"
            } else {
                "(the data in it)"
            },
        );
        // 1c. a Deployment with a generic ephemeral volume.
        let t = book.tag();
        let a = format!("{t}-a");
        let v1 = vec![
            dedicated(&a, ns_pol),
            obj("web", Some(&a), deployment(&t, "web", true, "x"), None),
        ];
        book.add(
            format!(
                "namespace {}: Deployment with ephemeral volume",
                word(ns_pol)
            ),
            vec![Step::Deploy(v1)],
            Op::Destroy,
            if ns_pol.is_some() {
                "go"
            } else {
                "(the data in it)"
            },
        );
        // 1d. a ClusterRoleBinding made by hand, owned by the namespace.
        let t = book.tag();
        let a = format!("{t}-a");
        let v1 = vec![
            dedicated(&a, ns_pol),
            obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
        ];
        book.add(
            format!("namespace {}: ClusterRoleBinding owned by the namespace", word(ns_pol)),
            vec![
                Step::Deploy(v1),
                Step::Create(json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRoleBinding",
                    "metadata": meta(&t, &format!("{t}-tenant"), None, owners(vec![owner("v1","Namespace","namespaces","-",&a,false)])),
                    "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":"view"},
                    "subjects":[{"kind":"Group","name":"tenant","apiGroup":"rbac.authorization.k8s.io"}]})),
            ],
            Op::Destroy,
            "go",
        );
        // 1e. a ConfigMap in another namespace, owned by this namespace.
        let t = book.tag();
        let (a, b) = (format!("{t}-a"), format!("{t}-b"));
        let v1 = vec![
            dedicated(&a, ns_pol),
            obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
        ];
        book.add(
            format!(
                "namespace {}: ConfigMap elsewhere owned by the namespace",
                word(ns_pol)
            ),
            vec![
                Step::Deploy(v1),
                Step::Create(namespace(&t, &b)),
                Step::Create(cm(
                    &t,
                    "copied",
                    Some(&b),
                    vec![owner("v1", "Namespace", "namespaces", "-", &a, false)],
                )),
            ],
            Op::Destroy,
            "go",
        );
        // 1f. a PersistentVolume made by hand, owned by the namespace.
        let t = book.tag();
        let a = format!("{t}-a");
        let v1 = vec![
            dedicated(&a, ns_pol),
            obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
        ];
        book.add(
            format!("namespace {}: PersistentVolume owned by the namespace", word(ns_pol)),
            vec![
                Step::Deploy(v1),
                Step::Create(json!({"apiVersion":"v1","kind":"PersistentVolume",
                    "metadata": meta(&t, &format!("{t}-volume"), None, owners(vec![owner("v1","Namespace","namespaces","-",&a,false)])),
                    "spec":{"capacity":{"storage":"1Mi"},"accessModes":["ReadWriteOnce"],
                        "persistentVolumeReclaimPolicy":"Retain","hostPath":{"path":format!("/tmp/{t}")}}})),
            ],
            Op::Destroy,
            // A namespace is deleted with Orphan: what names it as owner
            // outside it stays, with the word or without.
            "go",
        );
        // 1g. a custom resource made by hand, owning a Secret.
        let t = book.tag();
        let a = format!("{t}-a");
        let v1 = vec![
            dedicated(&a, ns_pol),
            obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
        ];
        book.add(
            format!(
                "namespace {}: custom resource owning a Secret",
                word(ns_pol)
            ),
            vec![
                Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                established(&t, "widgets"),
                Step::Deploy(v1),
                Step::Create(cr(&t, "Widget", "w", Some(&a), vec![])),
                Step::Create(secret(
                    &t,
                    "w-secret",
                    &a,
                    vec![owner(
                        &format!("{}/v1", group(&t)),
                        "Widget",
                        &format!("widgets.{}", group(&t)),
                        &a,
                        "w",
                        true,
                    )],
                )),
            ],
            Op::Destroy,
            "go",
        );
        // 1h. a ServiceAccount with a long-lived token made by hand.
        let t = book.tag();
        let a = format!("{t}-a");
        let sa = json!({"apiVersion":"v1","kind":"ServiceAccount","metadata": meta(&t, "builder", None, Value::Null)});
        let v1 = vec![dedicated(&a, ns_pol), obj("builder", Some(&a), sa, None)];
        book.add(
            format!("namespace {}: ServiceAccount with a token Secret", word(ns_pol)),
            vec![
                Step::Deploy(v1),
                Step::Create(json!({"apiVersion":"v1","kind":"Secret","type":"kubernetes.io/service-account-token",
                    "metadata":{"name":"builder-token","namespace":a,"labels":labels(&t),
                        "annotations":{"kubernetes.io/service-account.name":"builder"}}})),
            ],
            Op::Destroy,
            "go",
        );
    }

    // 2. A namespaced object removed from the program, in a namespace made
    // by hand, and what is owned through it.
    for pol in [None, Some(Pol::Destroy)] {
        // 2a. a Secret owned by a declared ConfigMap.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            format!("remove ConfigMap {}: owned Secret", word(pol)),
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    pol,
                )]),
                Step::Create(secret(
                    &t,
                    "precious",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", false)],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // 2b. a chain to a bound claim.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            format!(
                "remove ConfigMap {}: chain Secret, ConfigMap, bound claim",
                word(pol)
            ),
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    pol,
                )]),
                Step::Create(secret(
                    &t,
                    "link1",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", false)],
                )),
                Step::Create(cm(
                    &t,
                    "link2",
                    Some(&a),
                    vec![owner("v1", "Secret", "secrets", &a, "link1", false)],
                )),
                Step::Create(pvc(
                    &t,
                    "deep",
                    Some(&a),
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "link2", false)],
                )),
                Step::Bind(a.clone(), "deep".into()),
            ],
            Op::Deploy(vec![]),
            if pol.is_some() {
                "go"
            } else {
                "(the data in it)"
            },
        );
    }
    {
        // 2c. a Secret owned by a Deployment's ReplicaSet.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove Deployment: Secret owned by its ReplicaSet",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "web",
                    Some(&a),
                    deployment(&t, "web", false, "x"),
                    None,
                )]),
                Step::Sleep(3),
                Step::OwnedByFirst(
                    a.clone(),
                    "rs".into(),
                    "apps/v1".into(),
                    "ReplicaSet".into(),
                    secret(&t, "rs-secret", &a, vec![]),
                ),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // 2d. two owners, one stays.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove ConfigMap A: Secret owned by A and by hand-made B",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("a", Some(&a), cm(&t, "a", None, vec![]), None)]),
                Step::Create(cm(&t, "b", Some(&a), vec![])),
                Step::Create(secret(
                    &t,
                    "shared",
                    &a,
                    vec![
                        owner("v1", "ConfigMap", "configmaps", &a, "a", false),
                        owner("v1", "ConfigMap", "configmaps", &a, "b", false),
                    ],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // 2e. two declared owners, both removed.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove ConfigMaps A and B: Secret owned by both",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("a", Some(&a), cm(&t, "a", None, vec![]), None),
                    obj("b", Some(&a), cm(&t, "b", None, vec![]), None),
                ]),
                Step::Create(secret(
                    &t,
                    "shared",
                    &a,
                    vec![
                        owner("v1", "ConfigMap", "configmaps", &a, "a", false),
                        owner("v1", "ConfigMap", "configmaps", &a, "b", false),
                    ],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // 2f. a Job a ConfigMap controls, owning a Secret.
        let t = book.tag();
        let a = format!("{t}-a");
        let mut j = job(&t, "worker", "hi");
        j["metadata"]["namespace"] = json!(a);
        j["metadata"]["ownerReferences"] =
            json!([owner("v1", "ConfigMap", "configmaps", &a, "parent", true)]);
        book.add(
            "remove ConfigMap: a Job it controls owns a Secret",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    None,
                )]),
                Step::Create(j),
                Step::Create(secret(
                    &t,
                    "job-secret",
                    &a,
                    vec![owner("batch/v1", "Job", "jobs", &a, "worker", false)],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // 2g. a ServiceAccount whose token Secret was made by hand.
        let t = book.tag();
        let a = format!("{t}-a");
        let sa = json!({"apiVersion":"v1","kind":"ServiceAccount","metadata": meta(&t, "builder", None, Value::Null)});
        book.add(
            "remove ServiceAccount: long-lived token Secret made by hand",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("builder", Some(&a), sa, None)]),
                Step::Create(json!({"apiVersion":"v1","kind":"Secret","type":"kubernetes.io/service-account-token",
                    "metadata":{"name":"builder-token","namespace":a,"labels":labels(&t),
                        "annotations":{"kubernetes.io/service-account.name":"builder"}}})),
                Step::Sleep(2),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // 2i. a bare Pod owning a bound claim made by hand.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove Pod: bound claim it owns, made by hand",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(pvc(&t, "data", Some(&a), vec![])),
                Step::Bind(a.clone(), "data".into()),
                Step::Deploy(vec![obj("runner", Some(&a), pod(&t, "runner", false), None)]),
                Step::Patch("pvc".into(), a.clone(), "data".into(),
                    json!({"metadata":{"ownerReferences":[owner("v1","Pod","pods",&a,"runner",false)]}})),
            ],
            Op::Deploy(vec![]),
            "(the data in it)",
        );
        // 2j. a bare Pod with a generic ephemeral volume.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove Pod with ephemeral volume",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "runner",
                    Some(&a),
                    pod(&t, "runner", true),
                    Some(Pol::Destroy),
                )]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // 2k. a declared ConfigMap B patched by hand to be owned by A.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove ConfigMap A: declared B owned by A",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("a", Some(&a), cm(&t, "a", None, vec![]), None),
                    obj("b", Some(&a), cm(&t, "b", None, vec![]), None),
                ]),
                Step::Patch("cm".into(), a.clone(), "b".into(),
                    json!({"metadata":{"ownerReferences":[owner("v1","ConfigMap","configmaps",&a,"a",false)]}})),
            ],
            Op::Deploy(vec![obj("b", Some(&a), cm(&t, "b", None, vec![]), None)]),
            "the plan declares that object",
        );
        // 2l. the same, as a partial deploy that replaces A.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "partial deploy replacing ConfigMap A: declared B owned by A, left alone",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("a", Some(&a), cm(&t, "a", None, vec![]), None),
                    obj("b", Some(&a), cm(&t, "b", None, vec![]), None),
                ]),
                Step::Patch("cm".into(), a.clone(), "b".into(),
                    json!({"metadata":{"ownerReferences":[owner("v1","ConfigMap","configmaps",&a,"a",false)]}})),
            ],
            Op::Partial(
                vec![
                    obj("a", Some(&a), cm(&t, "a2", None, vec![]), None),
                    obj("b", Some(&a), cm(&t, "b", None, vec![]), None),
                ],
                vec!["a".into()],
            ),
            "the plan keeps that object as b",
        );
        // 2m. a Service declared, a selectorless one's hand-made slice.
        let t = book.tag();
        let a = format!("{t}-a");
        let svc = json!({"apiVersion":"v1","kind":"Service","metadata": meta(&t, "db", None, Value::Null),
            "spec":{"ports":[{"port":5432}]}});
        book.add(
            "remove selectorless Service: EndpointSlice made by hand, owned by it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("db", Some(&a), svc, None)]),
                Step::Create(json!({"apiVersion":"discovery.k8s.io/v1","kind":"EndpointSlice",
                    "metadata":{"name":"db-external","namespace":a,
                        "labels":{"review-scenario":t,"kubernetes.io/service-name":"db"},
                        "ownerReferences":[owner("v1","Service","services",&a,"db",false)]},
                    "addressType":"IPv4","ports":[{"port":5432}],"endpoints":[{"addresses":["10.1.2.3"]}]})),
            ],
            Op::Deploy(vec![]),
            "go",
        );
    }

    // 3. StatefulSets and their claims.
    for (deleted, scaled, pol, expect) in [
        // A StatefulSet is kept on removal unless the program says so.
        ("Delete", "Retain", None, "go"),
        ("Delete", "Retain", Some(Pol::Destroy), "go"),
        ("Retain", "Retain", Some(Pol::Destroy), "go"),
        ("Retain", "Delete", Some(Pol::Destroy), "go"),
    ] {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            format!(
                "remove StatefulSet whenDeleted={deleted} whenScaled={scaled} {}",
                word(pol)
            ),
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, deleted, scaled),
                    pol,
                )]),
            ],
            Op::Deploy(vec![]),
            expect,
        );
    }
    for (scaled, pol, expect) in [
        ("Delete", None, "(the data in it)"),
        ("Delete", Some(Pol::Destroy), "go"),
        ("Retain", None, "go"),
    ] {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            format!(
                "scale StatefulSet 2 to 1, whenScaled={scaled} {}",
                word(pol)
            ),
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", scaled),
                    pol,
                )]),
            ],
            Op::Deploy(vec![obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 1, "Retain", scaled),
                pol,
            )]),
            expect,
        );
    }
    {
        // A stage destroy: namespace and StatefulSet both with the word.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "destroy namespace .destroy() with StatefulSet .destroy() whenDeleted=Delete",
            vec![Step::Deploy(vec![
                dedicated(&a, Some(Pol::Destroy)),
                obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 1, "Delete", "Retain"),
                    Some(Pol::Destroy),
                ),
            ])],
            Op::Destroy,
            "go",
        );
        // The namespace with the word, the StatefulSet without.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "destroy namespace .destroy() with StatefulSet (no word) whenDeleted=Delete",
            vec![Step::Deploy(vec![
                dedicated(&a, Some(Pol::Destroy)),
                obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 1, "Delete", "Retain"),
                    None,
                ),
            ])],
            Op::Destroy,
            "the plan keeps that object",
        );
    }

    // 4. Definitions and custom resources.
    {
        let t = book.tag();
        let (a, b, c) = (format!("{t}-a"), format!("{t}-b"), format!("{t}-c"));
        let g = group(&t);
        let mut setup = vec![
            Step::Create(namespace(&t, &a)),
            Step::Create(namespace(&t, &b)),
            Step::Create(namespace(&t, &c)),
            Step::Deploy(vec![obj(
                "widgets",
                None,
                crd(&t, "Widget", "widgets", "Namespaced"),
                Some(Pol::Destroy),
            )]),
            established(&t, "widgets"),
        ];
        for ns in [&a, &b, &c] {
            setup.push(Step::Create(cr(&t, "Widget", "w", Some(ns), vec![])));
            setup.push(Step::Create(secret(
                &t,
                "w-secret",
                ns,
                vec![owner(
                    &format!("{g}/v1"),
                    "Widget",
                    &format!("widgets.{g}"),
                    ns,
                    "w",
                    true,
                )],
            )));
            setup.push(Step::Create(cm(
                &t,
                "w-config",
                Some(ns),
                vec![owner("v1", "Secret", "secrets", ns, "w-secret", false)],
            )));
        }
        book.add(
            "remove CRD .destroy(): instances in three namespaces owning chains",
            setup,
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove CRD (no word): retained",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "widgets",
                    None,
                    crd(&t, "Widget", "widgets", "Namespaced"),
                    None,
                )]),
                established(&t, "widgets"),
                Step::Create(cr(&t, "Widget", "w", Some(&a), vec![])),
            ],
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        let g = group(&t);
        book.add(
            "remove CRD .destroy(): instance owns a bound claim",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "widgets",
                    None,
                    crd(&t, "Widget", "widgets", "Namespaced"),
                    Some(Pol::Destroy),
                )]),
                established(&t, "widgets"),
                Step::Create(cr(&t, "Widget", "w", Some(&a), vec![])),
                Step::Create(pvc(
                    &t,
                    "w-data",
                    Some(&a),
                    vec![owner(
                        &format!("{g}/v1"),
                        "Widget",
                        &format!("widgets.{g}"),
                        &a,
                        "w",
                        true,
                    )],
                )),
                Step::Bind(a.clone(), "w-data".into()),
            ],
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        let g = group(&t);
        book.add(
            "remove cluster-scoped CRD .destroy(): instance owns a namespaced ConfigMap",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "clusterwidgets",
                    None,
                    crd(&t, "ClusterWidget", "clusterwidgets", "Cluster"),
                    Some(Pol::Destroy),
                )]),
                established(&t, "clusterwidgets"),
                Step::Create(cr(&t, "ClusterWidget", &format!("{t}-cw"), None, vec![])),
                Step::Create(cm(
                    &t,
                    "cw-config",
                    Some(&a),
                    vec![owner(
                        &format!("{g}/v1"),
                        "ClusterWidget",
                        &format!("clusterwidgets.{g}"),
                        "-",
                        &format!("{t}-cw"),
                        false,
                    )],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        book.add(
            "remove CRD .destroy(): ClusterRole owned by the definition",
            vec![
                Step::Deploy(vec![obj("widgets", None, crd(&t, "Widget", "widgets", "Namespaced"), Some(Pol::Destroy))]),
                established(&t, "widgets"),
                Step::Create(json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole",
                    "metadata": meta(&t, &format!("{t}-widget-editor"), None, owners(vec![owner("apiextensions.k8s.io/v1","CustomResourceDefinition","crd","-",&format!("widgets.{}", group(&t)),false)])),
                    "rules":[]})),
            ],
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        let g = group(&t);
        book.add(
            "remove declared custom resource: Secret owned by it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                established(&t, "widgets"),
                Step::Deploy(vec![obj(
                    "w",
                    Some(&a),
                    cr(&t, "Widget", "w", None, vec![]),
                    None,
                )]),
                Step::Create(secret(
                    &t,
                    "w-secret",
                    &a,
                    vec![owner(
                        &format!("{g}/v1"),
                        "Widget",
                        &format!("widgets.{g}"),
                        &a,
                        "w",
                        true,
                    )],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove CRD .destroy() while the program still declares an instance",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "widgets",
                    None,
                    crd(&t, "Widget", "widgets", "Namespaced"),
                    Some(Pol::Destroy),
                )]),
                established(&t, "widgets"),
                Step::Deploy(vec![
                    obj(
                        "widgets",
                        None,
                        crd(&t, "Widget", "widgets", "Namespaced"),
                        Some(Pol::Destroy),
                    ),
                    obj("w", Some(&a), cr(&t, "Widget", "w", None, vec![]), None),
                ]),
            ],
            Op::Deploy(vec![obj(
                "w",
                Some(&a),
                cr(&t, "Widget", "w", None, vec![]),
                None,
            )]),
            "the plan declares that object",
        );
    }

    // 5. Cluster-scoped objects, deleted with Orphan.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let role = json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole",
            "metadata": meta(&t, &format!("{t}-reader"), None, Value::Null),"rules":[]});
        book.add(
            "remove ClusterRole: RoleBinding made by hand owned by it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("reader", None, role, None)]),
                Step::Create(json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding",
                    "metadata": meta(&t, "read", Some(&a), owners(vec![owner("rbac.authorization.k8s.io/v1","ClusterRole","clusterroles","-",&format!("{t}-reader"),false)])),
                    "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":format!("{t}-reader")},
                    "subjects":[{"kind":"Group","name":"x","apiGroup":"rbac.authorization.k8s.io"}]})),
            ],
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        let sc = json!({"apiVersion":"storage.k8s.io/v1","kind":"StorageClass",
            "metadata": meta(&t, &format!("{t}-fast"), None, Value::Null),
            "provisioner":"rancher.io/local-path","volumeBindingMode":"WaitForFirstConsumer","reclaimPolicy":"Delete"});
        let mut claim = pvc(&t, "on-fast", Some(&a), vec![]);
        claim["spec"]["storageClassName"] = json!(format!("{t}-fast"));
        book.add(
            "remove StorageClass: bound claim of that class",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("fast", None, sc, None)]),
                Step::Create(claim),
                Step::Bind(a.clone(), "on-fast".into()),
            ],
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        let pc = json!({"apiVersion":"scheduling.k8s.io/v1","kind":"PriorityClass",
            "metadata": meta(&t, &format!("{t}-high"), None, Value::Null),"value":1000});
        book.add(
            "remove PriorityClass",
            vec![Step::Deploy(vec![obj("high", None, pc, None)])],
            Op::Deploy(vec![]),
            "go",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        let pv = json!({"apiVersion":"v1","kind":"PersistentVolume",
            "metadata": meta(&t, &format!("{t}-disk"), None, Value::Null),
            "spec":{"capacity":{"storage":"1Mi"},"accessModes":["ReadWriteOnce"],"storageClassName":"manual",
                "persistentVolumeReclaimPolicy":"Retain","hostPath":{"path":format!("/tmp/{t}")}}});
        let mut claim = pvc(&t, "on-disk", Some(&a), vec![]);
        claim["spec"]["storageClassName"] = json!("manual");
        claim["spec"]["volumeName"] = json!(format!("{t}-disk"));
        book.add(
            "remove PersistentVolume .destroy(): claim bound to it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("disk", None, pv, Some(Pol::Destroy))]),
                Step::Create(claim),
                Step::Sleep(3),
            ],
            Op::Deploy(vec![]),
            // Kubernetes keeps a volume while a claim is bound to it, and
            // the plan keeps the claim: it would wait for ever.
            "cannot be deleted while",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        let g = group(&t);
        book.add(
            "remove declared cluster-scoped custom resource: ConfigMap owned by it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "ClusterWidget", "clusterwidgets", "Cluster")),
                established(&t, "clusterwidgets"),
                Step::Deploy(vec![obj(
                    "cw",
                    None,
                    cr(&t, "ClusterWidget", &format!("{t}-cw"), None, vec![]),
                    None,
                )]),
                Step::Create(cm(
                    &t,
                    "cw-config",
                    Some(&a),
                    vec![owner(
                        &format!("{g}/v1"),
                        "ClusterWidget",
                        &format!("clusterwidgets.{g}"),
                        "-",
                        &format!("{t}-cw"),
                        false,
                    )],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
    }

    // 6. Bundles.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove bundle: ConfigMap and Deployment with an ephemeral volume, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![Decl::Bundle {
                    id: "app".into(),
                    ns: a.clone(),
                    objects: vec![
                        cm(&t, "settings", None, vec![]),
                        deployment(&t, "web", true, "x"),
                    ],
                    cluster: false,
                }]),
            ],
            Op::Deploy(vec![]),
            "(the data in it)",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        let mut keep = cm(&t, "kept", None, vec![]);
        keep["metadata"]["annotations"] = json!({"helm.sh/resource-policy":"keep"});
        book.add(
            "remove bundle: ConfigMap marked keep owning a Secret, and a claim",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![Decl::Bundle {
                    id: "app".into(),
                    ns: a.clone(),
                    objects: vec![
                        keep,
                        pvc(&t, "cache", None, vec![]),
                        cm(&t, "plain", None, vec![]),
                    ],
                    cluster: false,
                }]),
                Step::Create(secret(
                    &t,
                    "under-plain",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "plain", false)],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
    }

    // 7. Renames, moves and replacements.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "rename ConfigMap (replace): Secret owned by the old one",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "page",
                    Some(&a),
                    cm(&t, "page", None, vec![]),
                    None,
                )]),
                Step::Create(secret(
                    &t,
                    "under",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "page", false)],
                )),
            ],
            Op::Deploy(vec![obj(
                "page",
                Some(&a),
                cm(&t, "page2", None, vec![]),
                None,
            )]),
            "go",
        );
        let t = book.tag();
        let (a, b) = (format!("{t}-a"), format!("{t}-b"));
        book.add(
            "move ConfigMap to another namespace: Secret owned by the old one",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(namespace(&t, &b)),
                Step::Deploy(vec![obj(
                    "page",
                    Some(&a),
                    cm(&t, "page", None, vec![]),
                    None,
                )]),
                Step::Create(secret(
                    &t,
                    "under",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "page", false)],
                )),
            ],
            Op::Deploy(vec![obj(
                "page",
                Some(&b),
                cm(&t, "page", None, vec![]),
                None,
            )]),
            "go",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "change ID with renamed_from: nothing goes",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "page",
                    Some(&a),
                    cm(&t, "page", None, vec![]),
                    None,
                )]),
                Step::Create(secret(
                    &t,
                    "under",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "page", false)],
                )),
            ],
            Op::Deploy(vec![Decl::Obj {
                id: "settings".into(),
                ns: Some(a.clone()),
                json: cm(&t, "page", None, vec![]),
                pol: None,
                from: Some("page".into()),
            }]),
            "go",
        );
        for pol in [None, Some(Pol::Destroy)] {
            let t = book.tag();
            let a = format!("{t}-a");
            book.add(
                format!(
                    "replace Deployment (selector change, same name) {}: owned Secret and an ephemeral volume",
                    word(pol)
                ),
                vec![
                    Step::Create(namespace(&t, &a)),
                    Step::Deploy(vec![obj(
                        "web",
                        Some(&a),
                        deployment(&t, "web", true, "blue"),
                        pol,
                    )]),
                    Step::Create(secret(
                        &t,
                        "under",
                        &a,
                        vec![owner(
                            "apps/v1",
                            "Deployment",
                            "deployments",
                            &a,
                            "web",
                            false,
                        )],
                    )),
                ],
                Op::Deploy(vec![obj(
                    "web",
                    Some(&a),
                    deployment(&t, "web", true, "green"),
                    pol,
                )]),
                if pol.is_some() { "go" } else { "(the data in it)" },
            );
        }
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "replace Job with a fixed name (template change): ConfigMap owned by it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("once", Some(&a), job(&t, "once", "one"), None)]),
                Step::Create(cm(
                    &t,
                    "under",
                    Some(&a),
                    vec![owner("batch/v1", "Job", "jobs", &a, "once", false)],
                )),
            ],
            Op::Deploy(vec![obj("once", Some(&a), job(&t, "once", "two"), None)]),
            "go",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "replace Job by name (create first, then delete): ConfigMap owned by the old one",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("once", Some(&a), job(&t, "once-1", "one"), None)]),
                Step::Create(cm(
                    &t,
                    "under",
                    Some(&a),
                    vec![owner("batch/v1", "Job", "jobs", &a, "once-1", false)],
                )),
            ],
            Op::Deploy(vec![obj("once", Some(&a), job(&t, "once-2", "two"), None)]),
            "go",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "change kind under one ID: Deployment with an ephemeral volume becomes a Job, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "work",
                    Some(&a),
                    deployment(&t, "work", true, "x"),
                    None,
                )]),
                Step::Create(secret(
                    &t,
                    "under",
                    &a,
                    vec![owner(
                        "apps/v1",
                        "Deployment",
                        "deployments",
                        &a,
                        "work",
                        false,
                    )],
                )),
            ],
            Op::Deploy(vec![obj("work", Some(&a), job(&t, "work", "x"), None)]),
            "(the data in it)",
        );
    }

    // 8. Saved plans and what changes before they are applied.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved removal of ConfigMap: Secret owned by it appears before apply",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    None,
                )]),
            ],
            Op::Saved(
                vec![],
                vec![Step::Create(secret(
                    &t,
                    "late",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", false)],
                ))],
            ),
            "which the review did not show",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved destroy of namespace .destroy(): bound claim appears before apply",
            vec![Step::Deploy(vec![
                dedicated(&a, Some(Pol::Destroy)),
                obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
            ])],
            Op::SavedDestroy(vec![
                Step::Create(pvc(&t, "late", Some(&a), vec![])),
                Step::Bind(a.clone(), "late".into()),
            ]),
            "which the review did not show",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved destroy of namespace: loose Secret appears before apply",
            vec![Step::Deploy(vec![
                dedicated(&a, None),
                obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
            ])],
            Op::SavedDestroy(vec![Step::Create(secret(&t, "late", &a, vec![]))]),
            "which the review did not show",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved destroy of namespace: Secret named in review deleted before apply",
            vec![
                Step::Deploy(vec![
                    dedicated(&a, None),
                    obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
                ]),
                Step::Create(secret(&t, "early", &a, vec![])),
            ],
            Op::SavedDestroy(vec![Step::Kubectl(vec![
                "-n".into(),
                a.clone(),
                "delete".into(),
                "secret".into(),
                "early".into(),
            ])]),
            "go",
        );
    }

    // 9. Ordinary programs must not need the word.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let g = group(&t);
        let ordinary = |t: &str| -> Vec<Value> {
            vec![
                deployment(t, "web", false, "x"),
                json!({"apiVersion":"v1","kind":"Service","metadata": meta(t, "web", None, Value::Null),
                    "spec":{"type":"LoadBalancer","selector":{"app":"web"},"ports":[{"port":80}]}}),
                json!({"apiVersion":"networking.k8s.io/v1","kind":"Ingress","metadata": meta(t, "web", None, Value::Null),
                    "spec":{"rules":[{"host":"web.test","http":{"paths":[{"path":"/","pathType":"Prefix",
                        "backend":{"service":{"name":"web","port":{"number":80}}}}]}}]}}),
                json!({"apiVersion":"autoscaling/v2","kind":"HorizontalPodAutoscaler","metadata": meta(t, "web", None, Value::Null),
                    "spec":{"scaleTargetRef":{"apiVersion":"apps/v1","kind":"Deployment","name":"web"},"minReplicas":1,"maxReplicas":2,
                        "metrics":[{"type":"Resource","resource":{"name":"cpu","target":{"type":"Utilization","averageUtilization":80}}}]}}),
                json!({"apiVersion":"policy/v1","kind":"PodDisruptionBudget","metadata": meta(t, "web", None, Value::Null),
                    "spec":{"minAvailable":1,"selector":{"matchLabels":{"app":"web"}}}}),
                json!({"apiVersion":"v1","kind":"ServiceAccount","metadata": meta(t, "builder", None, Value::Null)}),
            ]
        };
        let ids = [
            "web",
            "web-svc",
            "web-ingress",
            "web-hpa",
            "web-pdb",
            "builder",
        ];
        let decls = |t: &str, a: &str| -> Vec<Decl> {
            let mut d = vec![dedicated(a, None)];
            for (id, value) in ids.iter().zip(ordinary(t)) {
                d.push(obj(id, Some(a), value, None));
            }
            d
        };
        let extras = |t: &str, a: &str, g: &str| -> Vec<Step> {
            vec![
                Step::Create(crd(t, "Certificate", "certificates", "Namespaced")),
                established(t, "certificates"),
                Step::Create(
                    json!({"apiVersion":"v1","kind":"Secret","type":"kubernetes.io/service-account-token",
                    "metadata":{"name":"builder-token","namespace":a,"labels":labels(t),
                        "annotations":{"kubernetes.io/service-account.name":"builder"}}}),
                ),
                Step::Create(cr(t, "Certificate", "web-tls", Some(a), vec![])),
                Step::Create(
                    json!({"apiVersion":"v1","kind":"Secret","type":"kubernetes.io/tls",
                    "metadata": meta(t, "web-tls", Some(a), owners(vec![owner(&format!("{g}/v1"),"Certificate",&format!("certificates.{g}"),a,"web-tls",true)])),
                    "stringData":{"tls.crt":"x","tls.key":"y"}}),
                ),
            ]
        };
        let mut setup = vec![Step::Deploy(decls(&t, &a))];
        setup.extend(extras(&t, &a, &g));
        book.add(
            "ordinary program: stage destroy without any word",
            setup,
            Op::Destroy,
            "go",
        );

        let t = book.tag();
        let a = format!("{t}-a");
        let g = group(&t);
        let mut setup = vec![Step::Deploy(decls(&t, &a))];
        setup.extend(extras(&t, &a, &g));
        book.add(
            "ordinary program: remove every object, keep the namespace",
            setup,
            Op::Deploy(vec![dedicated(&a, None)]),
            "go",
        );
    }

    // 10. A webhook-like policy that adds a sidecar to every pod in a
    // namespace, and an ordinary removal there.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "removal under a MutatingAdmissionPolicy that adds a sidecar",
            vec![
                Step::Create(namespace(&t, &a)),
                // A bare pod the policy would change is refused for it: this
                // one is there before the policy.
                Step::Deploy(vec![obj("runner", Some(&a), pod(&t, "runner", false), None)]),
                Step::Create(json!({"apiVersion":"admissionregistration.k8s.io/v1","kind":"MutatingAdmissionPolicy",
                    "metadata": meta(&t, &format!("{t}-sidecar"), None, Value::Null),
                    "spec":{"matchConstraints":{"resourceRules":[{"apiGroups":[""],"apiVersions":["v1"],"operations":["CREATE"],"resources":["pods"]}]},
                        "failurePolicy":"Fail","reinvocationPolicy":"Never",
                        "mutations":[{"patchType":"ApplyConfiguration","applyConfiguration":{"expression":
                            "Object{spec: Object.spec{containers: [Object.spec.containers{name: \"mesh\", image: \"registry.k8s.io/pause:3.10\", imagePullPolicy: \"IfNotPresent\"}]}}"}}]}})),
                Step::Create(json!({"apiVersion":"admissionregistration.k8s.io/v1","kind":"MutatingAdmissionPolicyBinding",
                    "metadata": meta(&t, &format!("{t}-sidecar"), None, Value::Null),
                    "spec":{"policyName":format!("{t}-sidecar"),"matchResources":{"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":a}}}}})),
                Step::Sleep(2),
                Step::Deploy(vec![obj("web", Some(&a), deployment(&t, "web", true, "x"), Some(Pol::Destroy)), obj("runner", Some(&a), pod(&t, "runner", false), None)]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
    }

    // 11. Foretelling: what a deploy that adds the word says a later
    // removal will do, then that removal.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "foretold: namespace gets .destroy() with a loose Secret and a bound claim, then destroy",
            vec![
                Step::Deploy(vec![dedicated(&a, None), obj("page", Some(&a), cm(&t, "page", None, vec![]), None)]),
                Step::Create(secret(&t, "loose", &a, vec![])),
                Step::Create(pvc(&t, "files", Some(&a), vec![])),
                Step::Bind(a.clone(), "files".into()),
                Step::Deploy(vec![dedicated(&a, Some(Pol::Destroy)), obj("page", Some(&a), cm(&t, "page", None, vec![]), None)]),
            ],
            Op::Destroy,
            "go",
        );
    }

    // Generated: a declared owner of each kind, removed, with a chain of
    // objects made by hand under it, at each depth.
    let roots: Vec<(&str, &str, &str, Root)> = vec![
        ("v1", "ConfigMap", "configmaps", |t, n| {
            cm(t, n, None, vec![])
        }),
        (
            "v1",
            "Secret",
            "secrets",
            // A program declares a Secret only as one it generates.
            |_, _| Value::Null,
        ),
        ("apps/v1", "Deployment", "deployments", |t, n| {
            deployment(t, n, false, "x")
        }),
        ("batch/v1", "Job", "jobs", |t, n| job(t, n, "x")),
        (
            "v1",
            "Service",
            "services",
            |t, n| json!({"apiVersion":"v1","kind":"Service","metadata": meta(t, n, None, Value::Null),"spec":{"ports":[{"port":80}]}}),
        ),
    ];
    let leaves: Vec<(&str, &str, &str, Leaf)> = vec![
        ("v1", "Secret", "secrets", |t, n, ns, o| secret(t, n, ns, o)),
        ("v1", "ConfigMap", "configmaps", |t, n, ns, o| {
            cm(t, n, Some(ns), o)
        }),
        (
            "v1",
            "Service",
            "services",
            |t, n, ns, o| json!({"apiVersion":"v1","kind":"Service","metadata": meta(t, n, Some(ns), owners(o)),"spec":{"ports":[{"port":80}]}}),
        ),
        ("apps/v1", "Deployment", "deployments", |t, n, ns, o| {
            let mut d = deployment(t, n, false, n);
            d["metadata"]["namespace"] = json!(ns);
            if !o.is_empty() {
                d["metadata"]["ownerReferences"] = json!(o);
            }
            d
        }),
    ];
    for (r, (api, kind, resource, make)) in roots.iter().enumerate() {
        for depth in 1..=3usize {
            let t = book.tag();
            let a = format!("{t}-a");
            let mut setup = vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![if *kind == "Secret" {
                    Decl::Generated {
                        name: "root".into(),
                        ns: a.clone(),
                    }
                } else {
                    obj("root", Some(&a), make(&t, "root"), Some(Pol::Destroy))
                }]),
                Step::Sleep(1),
            ];
            let (mut p_api, mut p_kind, mut p_res, mut p_name) = (
                api.to_string(),
                kind.to_string(),
                resource.to_string(),
                "root".to_string(),
            );
            for level in 0..depth {
                let (l_api, l_kind, l_res, l_make) = leaves[(r + level) % leaves.len()];
                let name = format!("l{level}");
                let controller = level % 2 == 1;
                setup.push(Step::Create(l_make(
                    &t,
                    &name,
                    &a,
                    vec![owner(&p_api, &p_kind, &p_res, &a, &p_name, controller)],
                )));
                (p_api, p_kind, p_res, p_name) = (l_api.into(), l_kind.into(), l_res.into(), name);
            }
            book.add(
                format!("generated: remove {kind} .destroy() with a chain of depth {depth}"),
                setup,
                Op::Deploy(vec![]),
                "go",
            );
        }
    }

    // 12. More, appended so earlier tags keep their meaning.
    {
        // A controller that keeps state elsewhere: on the custom
        // resource's deletion, its finalizer drops a ConfigMap in another
        // namespace, then lets the resource go.
        let t = book.tag();
        let (a, b) = (format!("{t}-a"), format!("{t}-b"));
        let mut db = cr(&t, "Database", "orders", None, vec![]);
        db["metadata"]["finalizers"] = json!(["review.example/drop-database"]);
        book.add(
            "remove custom resource whose controller drops state elsewhere on deletion",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(namespace(&t, &b)),
                Step::Create(crd(&t, "Database", "databases", "Namespaced")),
                established(&t, "databases"),
                Step::Create(cm(&t, "orders-data", Some(&b), vec![])),
                Step::Deploy(vec![obj("orders", Some(&a), db, None)]),
                Step::Controller(
                    format!("databases.{}", group(&t)),
                    a.clone(),
                    "orders".into(),
                    "cm".into(),
                    b.clone(),
                    "orders-data".into(),
                ),
            ],
            Op::Deploy(vec![]),
            // A controller acts on it as it goes: the plan names it under
            // the object's own removal, and what it does is outside the
            // guarantee.
            "go",
        );
        // A tenant: a cluster-scoped custom resource that owns a namespace.
        let t = book.tag();
        let (a, n) = (format!("{t}-a"), format!("{t}-tenant-ns"));
        let g = group(&t);
        book.add(
            "remove cluster-scoped custom resource owning a namespace with a claim",
            vec![
                Step::Create(crd(&t, "Tenant", "tenants", "Cluster")),
                established(&t, "tenants"),
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("tenant", None, cr(&t, "Tenant", &format!("{t}-acme"), None, vec![]), Some(Pol::Destroy))]),
                Step::Create(json!({"apiVersion":"v1","kind":"Namespace","metadata": meta(&t, &n, None, owners(vec![owner(&format!("{g}/v1"),"Tenant",&format!("tenants.{g}"),"-",&format!("{t}-acme"),true)]))})),
                Step::Create(pvc(&t, "files", Some(&n), vec![])),
                Step::Bind(n.clone(), "files".into()),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // Scale a StatefulSet to nothing.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "scale StatefulSet 2 to 0, whenScaled=Delete no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", "Delete"),
                    None,
                )]),
            ],
            Op::Deploy(vec![obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 0, "Retain", "Delete"),
                None,
            )]),
            "(the data in it)",
        );
        // Change only the retention policy of a StatefulSet: Retain to Delete.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "StatefulSet whenDeleted Retain to Delete, then removal with the word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 1, "Retain", "Retain"),
                    Some(Pol::Destroy),
                )]),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 1, "Delete", "Retain"),
                    Some(Pol::Destroy),
                )]),
                Step::Sleep(3),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove Pod: bound claim stays with a surviving ConfigMap owner",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(cm(&t, "keeper", Some(&a), vec![])),
                Step::Create(pvc(&t, "data", Some(&a), vec![])),
                Step::Bind(a.clone(), "data".into()),
                Step::Deploy(vec![obj("runner", Some(&a), pod(&t, "runner", false), None)]),
                Step::Patch("pvc".into(), a.clone(), "data".into(),
                    json!({"metadata":{"ownerReferences":[owner("v1","Pod","pods",&a,"runner",false),owner("v1","ConfigMap","configmaps",&a,"keeper",false)]}})),
            ],
            Op::Deploy(vec![]),
            "go",
        );
    }

    // 13. For each finding of the review that built this harness, and for
    // each update that deletes. Appended, so earlier tags keep their
    // meaning.
    {
        // An update that moves a StatefulSet's ordinals deletes the claims
        // of the ordinal it gives up.
        let t = book.tag();
        let a = format!("{t}-a");
        let mut moved = stateful_set(&t, "db", 2, "Retain", "Delete");
        moved["spec"]["ordinals"] = json!({"start": 1});
        book.add(
            "StatefulSet ordinals start 0 to 1, whenScaled=Delete with .destroy()",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", "Delete"),
                    Some(Pol::Destroy),
                )]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), moved, Some(Pol::Destroy))]),
            "go",
        );
        // A retention policy that starts to delete on a scale-down, after
        // a scale-down kept a claim.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "StatefulSet whenScaled Retain to Delete after a scale-down kept a claim",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", "Retain"),
                    Some(Pol::Destroy),
                )]),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 1, "Retain", "Retain"),
                    Some(Pol::Destroy),
                )]),
                Step::Sleep(3),
            ],
            Op::Deploy(vec![obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 1, "Retain", "Delete"),
                Some(Pol::Destroy),
            )]),
            "go",
        );
        // A claim template removed.
        let t = book.tag();
        let a = format!("{t}-a");
        let mut bare = stateful_set(&t, "db", 1, "Delete", "Delete");
        bare["spec"]
            .as_object_mut()
            .unwrap()
            .remove("volumeClaimTemplates");
        bare["spec"]["template"]["spec"]["containers"][0]
            .as_object_mut()
            .unwrap()
            .remove("volumeMounts");
        book.add(
            "StatefulSet claim template removed, with .destroy()",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 1, "Delete", "Delete"),
                    Some(Pol::Destroy),
                )]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), bare, Some(Pol::Destroy))]),
            "cannot change volumeClaimTemplates in place",
        );
        // A Deployment that drops its generic ephemeral volume: the old
        // pods' scratch goes with them, as a rollout's always does.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "Deployment drops its ephemeral volume",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "web",
                    Some(&a),
                    deployment(&t, "web", true, "x"),
                    None,
                )]),
            ],
            Op::Deploy(vec![obj(
                "web",
                Some(&a),
                deployment(&t, "web", false, "x"),
                None,
            )]),
            "go",
        );
        // A scale-down takes a claim, and what names the claim as owner.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "scale StatefulSet 2 to 1, whenScaled=Delete with .destroy(): Secret owned by the claim",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 2, "Retain", "Delete"), Some(Pol::Destroy))]),
                Step::Create(secret(&t, "claim-note", &a, vec![owner("v1","PersistentVolumeClaim","persistentvolumeclaims",&a,"files-db-1",false)])),
            ],
            Op::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 1, "Retain", "Delete"), Some(Pol::Destroy))]),
            "go",
        );
        // A declared claim removed while a Deployment the plan keeps
        // mounts it: Kubernetes would keep it for ever.
        let t = book.tag();
        let a = format!("{t}-a");
        let mut mounted = deployment(&t, "web", false, "x");
        mounted["spec"]["template"]["spec"]["volumes"] =
            json!([{"name":"data","persistentVolumeClaim":{"claimName":"data"}}]);
        mounted["spec"]["template"]["spec"]["containers"][0]["volumeMounts"] =
            json!([{"name":"data","mountPath":"/data"}]);
        book.add(
            "remove declared claim .destroy() a kept Deployment mounts",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj(
                        "data",
                        Some(&a),
                        pvc(&t, "data", None, vec![]),
                        Some(Pol::Destroy),
                    ),
                    obj("web", Some(&a), mounted.clone(), None),
                ]),
            ],
            Op::Deploy(vec![obj("web", Some(&a), mounted, None)]),
            "cannot be deleted while",
        );
        // A Service without a selector, and its Endpoints made by hand:
        // the endpoints controller deletes them by name with it.
        let t = book.tag();
        let a = format!("{t}-a");
        let svc = json!({"apiVersion":"v1","kind":"Service","metadata": meta(&t, "db", None, Value::Null),
            "spec":{"ports":[{"port":5432}]}});
        book.add(
            "remove selectorless Service: Endpoints made by hand",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("db", Some(&a), svc, None)]),
                Step::Create(json!({"apiVersion":"v1","kind":"Endpoints",
                    "metadata":{"name":"db","namespace":a,"labels":labels(&t)},
                    "subsets":[{"addresses":[{"ip":"10.1.2.3"}],"ports":[{"port":5432}]}]})),
                Step::Sleep(2),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // The controller that drops state elsewhere, with the word.
        let t = book.tag();
        let (a, b) = (format!("{t}-a"), format!("{t}-b"));
        let mut db = cr(&t, "Database", "orders", None, vec![]);
        db["metadata"]["finalizers"] = json!(["review.example/drop-database"]);
        book.add(
            "remove custom resource with .destroy() whose controller drops state elsewhere",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(namespace(&t, &b)),
                Step::Create(crd(&t, "Database", "databases", "Namespaced")),
                established(&t, "databases"),
                Step::Create(cm(&t, "orders-data", Some(&b), vec![])),
                Step::Deploy(vec![obj("orders", Some(&a), db, Some(Pol::Destroy))]),
                Step::Controller(
                    format!("databases.{}", group(&t)),
                    a.clone(),
                    "orders".into(),
                    "cm".into(),
                    b.clone(),
                    "orders-data".into(),
                ),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // A VolumeSnapshot whose content its deletion deletes holds data:
        // with the namespace's word, and without.
        for pol in [Some(Pol::Destroy), None] {
            let t = book.tag();
            let a = format!("{t}-a");
            let content = format!("{t}-content");
            let setup = vec![
                Step::Deploy(vec![
                    dedicated(&a, pol),
                    obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
                ]),
                Step::Create(
                    json!({"apiVersion":"snapshot.storage.k8s.io/v1","kind":"VolumeSnapshotContent",
                    "metadata": meta(&t, &content, None, Value::Null),
                    "spec":{"deletionPolicy":"Delete","driver":"review.example",
                        "source":{"snapshotHandle":"snap-1"},
                        "volumeSnapshotRef":{"name":"nightly","namespace":a}}}),
                ),
                Step::Create(
                    json!({"apiVersion":"snapshot.storage.k8s.io/v1","kind":"VolumeSnapshot",
                    "metadata":{"name":"nightly","namespace":a,"labels":labels(&t),
                        "finalizers":["snapshot.storage.kubernetes.io/volumesnapshot-bound-protection"]},
                    "spec":{"source":{"volumeSnapshotContentName":content}},
                    "status":{"boundVolumeSnapshotContentName":content,"readyToUse":true}}),
                ),
                // The snapshot controller deletes the content as the snapshot goes.
                Step::Controller(
                    "volumesnapshots.snapshot.storage.k8s.io".into(),
                    a.clone(),
                    "nightly".into(),
                    "volumesnapshotcontents.snapshot.storage.k8s.io".into(),
                    a.clone(),
                    content.clone(),
                ),
            ];
            book.add(
                format!(
                    "namespace {}: VolumeSnapshot whose content goes with it",
                    word(pol)
                ),
                setup,
                Op::Destroy,
                if pol.is_some() {
                    "go"
                } else {
                    "(the snapshot it holds)"
                },
            );
        }
        // A bare Pod with the default service account's token mounted.
        let t = book.tag();
        let a = format!("{t}-a");
        let mut runner = pod(&t, "runner", false);
        runner["spec"]
            .as_object_mut()
            .unwrap()
            .remove("automountServiceAccountToken");
        book.add(
            "bare Pod with the service account token: deploy and remove",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("runner", Some(&a), runner, None)]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // A long-lived token that owns a ConfigMap.
        let t = book.tag();
        let a = format!("{t}-a");
        let sa = json!({"apiVersion":"v1","kind":"ServiceAccount","metadata": meta(&t, "builder", None, Value::Null)});
        book.add(
            "remove ServiceAccount: its token Secret owns a ConfigMap",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("builder", Some(&a), sa, None)]),
                Step::Create(json!({"apiVersion":"v1","kind":"Secret","type":"kubernetes.io/service-account-token",
                    "metadata":{"name":"builder-token","namespace":a,"labels":labels(&t),
                        "annotations":{"kubernetes.io/service-account.name":"builder"}}})),
                Step::Sleep(2),
                Step::Create(cm(&t, "token-note", Some(&a), vec![owner("v1","Secret","secrets",&a,"builder-token",false)])),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        // Replacing a rolling Deployment: what names its ReplicaSet goes
        // when the replacement retires it.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "replace Deployment (selector change): Secret owned by its ReplicaSet",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "web",
                    Some(&a),
                    deployment(&t, "web", false, "blue"),
                    None,
                )]),
                Step::Sleep(3),
                Step::OwnedByFirst(
                    a.clone(),
                    "rs".into(),
                    "apps/v1".into(),
                    "ReplicaSet".into(),
                    secret(&t, "rs-secret", &a, vec![]),
                ),
            ],
            Op::Deploy(vec![obj(
                "web",
                Some(&a),
                deployment(&t, "web", false, "green"),
                None,
            )]),
            "go",
        );
        // A namespace with many objects made by hand.
        let t = book.tag();
        let a = format!("{t}-a");
        let mut setup = vec![Step::Deploy(vec![
            dedicated(&a, None),
            obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
        ])];
        for i in 0..30 {
            setup.push(Step::Create(secret(&t, &format!("s{i}"), &a, vec![])));
        }
        book.add(
            "namespace no word: thirty Secrets made by hand",
            setup,
            Op::Destroy,
            "go",
        );
        // A Secret that a declared ConfigMap and the namespace both own:
        // it stays while the namespace does.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove ConfigMap: Secret owned by it and by its namespace",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    None,
                )]),
                Step::Create(secret(
                    &t,
                    "both",
                    &a,
                    vec![
                        owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
                        owner("v1", "Namespace", "namespaces", "-", &a, false),
                    ],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
    }

    // 14. The review of the fifth attempt. Appended, so earlier tags keep
    // their meaning.
    review::more(&mut book);

    // 15. The scope of the guarantee: each row of the table of machinery,
    // what other controllers delete on a change to their own object, and
    // what the guide puts outside the guarantee.
    scope::more(&mut book);

    review6::more(&mut book);

    book.all
}

/// The definitions of volume snapshots, as the snapshot controller's
/// project installs them, reduced to what the scenarios use. Shared by the
/// scenarios that need them and left installed.
pub(super) fn install_snapshots(chosen: &[Scenario]) {
    if !chosen.iter().flat_map(|s| &s.setup).any(
        |step| matches!(step, Step::Create(o) if o["apiVersion"] == "snapshot.storage.k8s.io/v1"),
    ) {
        return;
    }
    let definition = |kind: &str, plural: &str, scope: &str| {
        json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
            "metadata":{"name":format!("{plural}.snapshot.storage.k8s.io"),
                "annotations":{"api-approved.kubernetes.io":"https://github.com/kubernetes-csi/external-snapshotter/pull/955"}},
            "spec":{"group":"snapshot.storage.k8s.io","scope":scope,
                "names":{"plural":plural,"singular":kind.to_lowercase(),"kind":kind},
                "versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":
                    {"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}})
    };
    for object in [
        definition("VolumeSnapshot", "volumesnapshots", "Namespaced"),
        definition("VolumeSnapshotContent", "volumesnapshotcontents", "Cluster"),
    ] {
        let name = object["metadata"]["name"].as_str().unwrap();
        let (ok, _, error) =
            crate::kubectl_stdin(&["apply", "--server-side", "-f", "-"], &object.to_string());
        assert!(ok, "could not install {name}: {error}");
        let (ok, _, error) = crate::kubectl(&[
            "wait",
            "--for=condition=Established",
            "--timeout=60s",
            "crd",
            name,
        ]);
        assert!(ok, "{name} was not established: {error}");
    }
}
