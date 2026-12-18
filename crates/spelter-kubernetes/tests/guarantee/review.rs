//! Scenarios added by the review of the fifth attempt, by class: what an
//! `Orphan` deletion leaves when the garbage collector does not watch a new
//! kind yet, a deployer that may not list a kind, updates that make a
//! controller delete, controllers that delete by name, owners across
//! scopes, two stacks, three namespaces, replacements, a cluster that
//! changes between a saved plan and its apply, and co-owners Kubernetes
//! puts in every namespace.

use serde_json::{Value, json};

use super::{
    ALPINE, Book, cm, cr, crd, dedicated, deployment, established, group, meta, namespace, obj,
    owner, owners, pvc, secret, stateful_set,
};
use crate::{Decl, Op, Pol, Step};

fn kubectl(args: &[&str]) -> Step {
    Step::Kubectl(args.iter().map(|a| (*a).to_owned()).collect())
}

fn cluster_role(tag: &str, name: &str) -> Value {
    json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole",
        "metadata": meta(tag, name, None, Value::Null),
        "rules":[{"apiGroups":[""],"resources":["configmaps"],"verbs":["get"]}]})
}

fn cron_job(tag: &str, name: &str, kept: u32) -> Value {
    json!({"apiVersion":"batch/v1","kind":"CronJob","metadata": meta(tag, name, None, Value::Null),
        "spec":{"schedule":"0 0 1 1 *","successfulJobsHistoryLimit":kept,"failedJobsHistoryLimit":1,
            "jobTemplate":{"spec":{"backoffLimit":0,"template":{"spec":{"restartPolicy":"Never",
                "terminationGracePeriodSeconds":0,
                "containers":[{"name":"c","image":ALPINE,"command":["echo","x"]}]}}}}}})
}

fn selectorless(tag: &str, name: &str) -> Value {
    json!({"apiVersion":"v1","kind":"Service","metadata": meta(tag, name, None, Value::Null),
        "spec":{"ports":[{"port":5432}]}})
}

fn endpoints(tag: &str, name: &str, ns: &str, own: Vec<Value>) -> Value {
    json!({"apiVersion":"v1","kind":"Endpoints","metadata": meta(tag, name, Some(ns), owners(own)),
        "subsets":[{"addresses":[{"ip":"10.1.2.3"}],"ports":[{"port":5432}]}]})
}

fn token(tag: &str, ns: &str, account: &str, own: Vec<Value>) -> Value {
    let mut m = meta(tag, &format!("{account}-token"), Some(ns), owners(own));
    m["annotations"] = json!({"kubernetes.io/service-account.name": account});
    json!({"apiVersion":"v1","kind":"Secret","type":"kubernetes.io/service-account-token","metadata": m})
}

fn account(tag: &str, name: &str) -> Value {
    json!({"apiVersion":"v1","kind":"ServiceAccount","metadata": meta(tag, name, None, Value::Null)})
}

fn widget_owned(tag: &str, name: &str, ns: &str, own: Vec<Value>) -> Value {
    cr(tag, "Widget", name, Some(ns), own)
}

fn widget_api(tag: &str) -> String {
    format!("{}/v1", group(tag))
}

fn restricted(book: &mut Book, group: String) {
    book.all.last_mut().unwrap().deployer = Some(group);
}

fn linger(book: &mut Book, seconds: u64) {
    book.all.last_mut().unwrap().linger = seconds;
}

fn without_replicas(mut set: Value) -> Value {
    set["spec"].as_object_mut().unwrap().remove("replicas");
    set
}

fn revised(mut value: Value, revision: &str) -> Value {
    value["spec"]["template"]["metadata"]["annotations"] = json!({ "revision": revision });
    value
}

pub(super) fn more(book: &mut Book) {
    // A. An Orphan deletion soon after a definition appears: the garbage
    // collector does not yet watch the kind, so it does not orphan what of
    // that kind names the deleted owner, and deletes it once it watches.
    {
        // A1. A stage destroy: the namespace is deleted with Orphan.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "namespace no word: cluster-scoped custom resource of a kind defined just before, owned by the namespace",
            vec![
                Step::Create(crd(&t, "Tenant", "tenants", "Cluster")),
                established(&t, "tenants"),
                Step::Deploy(vec![
                    dedicated(&a, None),
                    obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
                ]),
                Step::Create(cr(
                    &t,
                    "Tenant",
                    &format!("{t}-acme"),
                    None,
                    vec![owner("v1", "Namespace", "namespaces", "-", &a, false)],
                )),
            ],
            Op::Destroy,
            "go",
        );
        linger(book, 40);
        // A2. Any other cluster-scoped object is deleted with Orphan.
        let t = book.tag();
        let a = format!("{t}-a");
        let reader = format!("{t}-reader");
        book.add(
            "remove ClusterRole: custom resource of a kind defined just before, owned by it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                established(&t, "widgets"),
                Step::Deploy(vec![obj("reader", None, cluster_role(&t, &reader), None)]),
                Step::Create(widget_owned(
                    &t,
                    "w",
                    &a,
                    vec![owner(
                        "rbac.authorization.k8s.io/v1",
                        "ClusterRole",
                        "clusterroles",
                        "-",
                        &reader,
                        false,
                    )],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 40);
        // A3. A deployer that may not list the kind deletes alone, with
        // Orphan, relying on the garbage collector to watch the kind.
        for wait in [false, true] {
            let t = book.tag();
            let a = format!("{t}-a");
            // Long before: as long as the garbage collector may take to
            // watch a kind, two of its 30-second discovery syncs and the
            // first list, so that the deployer needs no wait.
            let defined = if wait {
                vec![established(&t, "widgets"), Step::Sleep(65)]
            } else {
                vec![established(&t, "widgets")]
            };
            book.add(
                format!(
                    "restricted deployer removes a ConfigMap: a Widget it may not list, owned by it, kind defined {}",
                    if wait { "long before" } else { "just before" }
                ),
                [
                    vec![
                        Step::Create(namespace(&t, &a)),
                        Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                    ],
                    defined,
                    vec![Step::Deploy(vec![
                        obj("parent", Some(&a), cm(&t, "parent", None, vec![]), None),
                        obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
                    ]),
                    Step::Create(widget_owned(
                        &t,
                        "hidden",
                        &a,
                        vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", false)],
                    ))],
                ]
                .concat(),
                Op::Deploy(vec![obj("page", Some(&a), cm(&t, "page", None, vec![]), None)]),
                "go",
            );
            restricted(book, group(&t));
            linger(book, 40);
        }
        // A4. A definition is deleted with the orphan finalizer.
        let t = book.tag();
        let a = format!("{t}-a");
        let g = group(&t);
        book.add(
            "remove CRD .destroy(): custom resource of another kind defined just before, owned by the definition",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "Gadget", "gadgets", "Namespaced")),
                established(&t, "gadgets"),
                Step::Deploy(vec![obj(
                    "widgets",
                    None,
                    crd(&t, "Widget", "widgets", "Namespaced"),
                    Some(Pol::Destroy),
                )]),
                Step::Create(cr(
                    &t,
                    "Gadget",
                    "g",
                    Some(&a),
                    vec![owner(
                        "apiextensions.k8s.io/v1",
                        "CustomResourceDefinition",
                        "customresourcedefinitions",
                        "-",
                        &format!("widgets.{g}"),
                        false,
                    )],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 40);
        // A5. A rolling Deployment making way for its replacement is
        // deleted with Orphan.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "replace Deployment (selector change): custom resource of a kind defined just before, owned by it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                established(&t, "widgets"),
                Step::Deploy(vec![obj("web", Some(&a), deployment(&t, "web", false, "blue"), None)]),
                Step::Create(widget_owned(
                    &t,
                    "w",
                    &a,
                    vec![owner("apps/v1", "Deployment", "deployments", &a, "web", false)],
                )),
            ],
            Op::Deploy(vec![obj("web", Some(&a), deployment(&t, "web", false, "green"), None)]),
            "go",
        );
        linger(book, 40);
    }

    // B. A deployer that may not list a kind, the definition long known.
    {
        // B1. A Secret two deletions own, one of them cluster-scoped.
        let t = book.tag();
        let a = format!("{t}-a");
        let reader = format!("{t}-reader");
        let both = vec![
            owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
            owner(
                "rbac.authorization.k8s.io/v1",
                "ClusterRole",
                "clusterroles",
                "-",
                &reader,
                false,
            ),
        ];
        book.add(
            "restricted deployer removes ConfigMap A and ClusterRole C: Secret owned by both",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                established(&t, "widgets"),
                Step::Deploy(vec![
                    obj("parent", Some(&a), cm(&t, "parent", None, vec![]), None),
                    obj("reader", None, cluster_role(&t, &reader), None),
                ]),
                Step::Create(secret(&t, "both", &a, both.clone())),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        restricted(book, group(&t));
        linger(book, 10);
        // B1'. The same, with every kind listed.
        let t = book.tag();
        let a = format!("{t}-a");
        let reader = format!("{t}-reader");
        let both = vec![
            owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
            owner(
                "rbac.authorization.k8s.io/v1",
                "ClusterRole",
                "clusterroles",
                "-",
                &reader,
                false,
            ),
        ];
        book.add(
            "remove ConfigMap A and ClusterRole C: Secret owned by both",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("parent", Some(&a), cm(&t, "parent", None, vec![]), None),
                    obj("reader", None, cluster_role(&t, &reader), None),
                ]),
                Step::Create(secret(&t, "both", &a, both)),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 10);
        // B2. Workloads deleted one object at a time.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "restricted deployer removes StatefulSet .destroy() whenDeleted=Delete, a Deployment and a finished Job",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                established(&t, "widgets"),
                Step::Deploy(vec![
                    obj("db", Some(&a), stateful_set(&t, "db", 1, "Delete", "Retain"), Some(Pol::Destroy)),
                    obj("web", Some(&a), deployment(&t, "web", true, "x"), Some(Pol::Destroy)),
                    obj("run", Some(&a), super::job(&t, "run", "x"), None),
                ]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        restricted(book, group(&t));
        linger(book, 10);
    }

    // C. Updates that make a controller delete.
    {
        // C1. The TTL controller deletes a finished Job, and what it owns.
        let t = book.tag();
        let a = format!("{t}-a");
        let mut ttl = super::job(&t, "run", "x");
        ttl["spec"]["ttlSecondsAfterFinished"] = json!(0);
        book.add(
            "update: finished Job gains ttlSecondsAfterFinished 0: Secret owned by it",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("run", Some(&a), super::job(&t, "run", "x"), None)]),
                kubectl(&[
                    "-n",
                    &a,
                    "wait",
                    "--for=condition=complete",
                    "job/run",
                    "--timeout=120s",
                ]),
                Step::Create(secret(
                    &t,
                    "note",
                    &a,
                    vec![owner("batch/v1", "Job", "jobs", &a, "run", false)],
                )),
            ],
            Op::Deploy(vec![obj("run", Some(&a), ttl, None)]),
            "ttl 0",
        );
        linger(book, 15);
        // C2. The CronJob controller deletes finished Jobs beyond its
        // history limit, and what they own.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "update: CronJob history limit 3 to 0: a finished Job it owns, and a Secret owned by that Job",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("nightly", Some(&a), cron_job(&t, "nightly", 3), None)]),
                kubectl(&["-n", &a, "create", "job", "run1", "--from=cronjob/nightly"]),
                kubectl(&["-n", &a, "wait", "--for=condition=complete", "job/run1", "--timeout=120s"]),
                Step::Create(secret(
                    &t,
                    "note",
                    &a,
                    vec![owner("batch/v1", "Job", "jobs", &a, "run1", false)],
                )),
            ],
            Op::Deploy(vec![obj("nightly", Some(&a), cron_job(&t, "nightly", 0), None)]),
            "go",
        );
        linger(book, 15);
        // C3. The Deployment controller deletes old ReplicaSets beyond its
        // history limit, and what they own.
        let t = book.tag();
        let a = format!("{t}-a");
        let second = revised(deployment(&t, "web", false, "x"), "2");
        let mut short = second.clone();
        short["spec"]["revisionHistoryLimit"] = json!(0);
        book.add(
            "update: Deployment history limit to 0: old ReplicaSet owning a Secret",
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
                    secret(&t, "rs-note", &a, vec![]),
                ),
                Step::Deploy(vec![obj("web", Some(&a), second, None)]),
                Step::Sleep(5),
            ],
            Op::Deploy(vec![obj("web", Some(&a), short, None)]),
            "go",
        );
        linger(book, 10);
        // C4. An HPA bounds a StatefulSet below its replicas: it scales
        // down whatever metrics say, and the claim goes with its data.
        let t = book.tag();
        let a = format!("{t}-a");
        let hpa = json!({"apiVersion":"autoscaling/v2","kind":"HorizontalPodAutoscaler",
            "metadata": meta(&t, "db", None, Value::Null),
            "spec":{"scaleTargetRef":{"apiVersion":"apps/v1","kind":"StatefulSet","name":"db"},
                "minReplicas":1,"maxReplicas":1,
                "metrics":[{"type":"Resource","resource":{"name":"cpu",
                    "target":{"type":"Utilization","averageUtilization":50}}}]}});
        book.add(
            "create HPA with maxReplicas 1 on a StatefulSet of 2, whenScaled=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", "Delete"),
                    None,
                )]),
            ],
            Op::Deploy(vec![
                obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", "Delete"),
                    None,
                ),
                obj("scaler", Some(&a), hpa, None),
            ]),
            "(the data in it)",
        );
        linger(book, 45);
        // C5. The program leaves replicas to someone else: the forecast
        // reads them from the program, not from what the update writes.
        let t = book.tag();
        let a = format!("{t}-a");
        let free = without_replicas(stateful_set(&t, "db", 1, "Retain", "Delete"));
        book.add(
            "update a StatefulSet that leaves replicas to a scaler (now 2), whenScaled=Delete, with .destroy()",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("db", Some(&a), free.clone(), Some(Pol::Destroy))]),
                kubectl(&["-n", &a, "scale", "statefulset/db", "--replicas=2"]),
                kubectl(&["-n", &a, "rollout", "status", "statefulset/db", "--timeout=120s"]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), revised(free, "2"), Some(Pol::Destroy))]),
            "go",
        );
        linger(book, 10);
        // C6. A create that was never confirmed: the next deploy updates
        // without asking the provider what the update takes.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "StatefulSet whose create was interrupted, then scaled 2 to 1, whenScaled=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::DeployInterrupted(
                    vec![obj("db", Some(&a), stateful_set(&t, "db", 2, "Retain", "Delete"), None)],
                    4000,
                ),
                Step::Until(vec![
                    "-n".into(),
                    a.clone(),
                    "wait".into(),
                    "--for=jsonpath={.status.phase}=Bound".into(),
                    "pvc/files-db-1".into(),
                    "--timeout=5s".into(),
                ]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 1, "Retain", "Delete"), None)]),
            "(the data in it)",
        );
        linger(book, 10);
        // C7. An immutable ConfigMap whose data changes is replaced.
        let t = book.tag();
        let a = format!("{t}-a");
        let mut frozen = cm(&t, "conf", None, vec![]);
        frozen["immutable"] = json!(true);
        let mut thawed = frozen.clone();
        thawed["data"] = json!({"a": "c"});
        book.add(
            "update an immutable ConfigMap's data (replace): Secret owned by the old one",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("conf", Some(&a), frozen, None)]),
                Step::Create(secret(
                    &t,
                    "note",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "conf", false)],
                )),
            ],
            Op::Deploy(vec![obj("conf", Some(&a), thawed, None)]),
            "go",
        );
        // C8. A scale-down whose claim something kept also owns: the
        // garbage collector keeps it.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "scale StatefulSet 2 to 1, whenScaled=Delete, .destroy(): the claim also owned by a ConfigMap the plan keeps",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("db", Some(&a), stateful_set(&t, "db", 2, "Retain", "Delete"), Some(Pol::Destroy)),
                    obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None),
                ]),
                Step::Patch(
                    "pvc".into(),
                    a.clone(),
                    "files-db-1".into(),
                    json!({"metadata":{"ownerReferences":[owner("v1","ConfigMap","configmaps",&a,"keep",false)]}}),
                ),
            ],
            Op::Deploy(vec![
                obj("db", Some(&a), stateful_set(&t, "db", 1, "Retain", "Delete"), Some(Pol::Destroy)),
                obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None),
            ]),
            "go",
        );
        linger(book, 10);
    }

    // D. Controllers that delete by name, whatever else owns the object.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove selectorless Service: Endpoints made by hand, owned by a ConfigMap the plan keeps",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("db", Some(&a), selectorless(&t, "db"), None),
                    obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None),
                ]),
                Step::Create(endpoints(
                    &t,
                    "db",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "keep", false)],
                )),
                Step::Sleep(2),
            ],
            Op::Deploy(vec![obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None)]),
            "go",
        );
        linger(book, 5);
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove ServiceAccount: token Secret made by hand, owned by a ConfigMap the plan keeps",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("builder", Some(&a), account(&t, "builder"), None),
                    obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None),
                ]),
                Step::Create(token(
                    &t,
                    &a,
                    "builder",
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "keep", false)],
                )),
                Step::Sleep(2),
            ],
            Op::Deploy(vec![obj(
                "keep",
                Some(&a),
                cm(&t, "keep", None, vec![]),
                None,
            )]),
            "go",
        );
        linger(book, 5);
    }

    // E. Owner and owned across scopes.
    {
        // E1. A cluster-scoped object naming a namespaced owner: the
        // garbage collector cannot resolve it, and leaves it.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove ConfigMap: ClusterRole made by hand naming it as owner",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    None,
                )]),
                Step::Create({
                    let mut role = cluster_role(&t, &format!("{t}-dependent"));
                    role["metadata"]["ownerReferences"] =
                        json!([owner("v1", "ConfigMap", "configmaps", &a, "parent", false)]);
                    role
                }),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 5);
        // E2. A namespace made by hand that names the stage's namespace as
        // owner, with a claim in it.
        let t = book.tag();
        let a = format!("{t}-a");
        let child = format!("{t}-child");
        book.add(
            "namespace no word: namespace made by hand owned by it, holding a bound claim",
            vec![
                Step::Deploy(vec![
                    dedicated(&a, None),
                    obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
                ]),
                Step::Create(json!({"apiVersion":"v1","kind":"Namespace",
                    "metadata": meta(&t, &child, None, owners(vec![owner("v1","Namespace","namespaces","-",&a,false)]))})),
                Step::Create(pvc(&t, "files", Some(&child), vec![])),
                Step::Bind(child.clone(), "files".into()),
            ],
            Op::Destroy,
            "go",
        );
        linger(book, 5);
        // E3. A PersistentVolume naming a namespaced custom resource as
        // owner: unresolvable, so it stays.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove declared custom resource: PersistentVolume naming it as owner",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                established(&t, "widgets"),
                Step::Deploy(vec![obj("w", Some(&a), cr(&t, "Widget", "w", None, vec![]), None)]),
                Step::Create(json!({"apiVersion":"v1","kind":"PersistentVolume",
                    "metadata": meta(&t, &format!("{t}-volume"), None, owners(vec![owner(&widget_api(&t),"Widget",&format!("widgets.{}", group(&t)),&a,"w",false)])),
                    "spec":{"capacity":{"storage":"1Mi"},"accessModes":["ReadWriteOnce"],
                        "persistentVolumeReclaimPolicy":"Retain","hostPath":{"path":format!("/tmp/{t}")}}})),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 5);
    }

    // F. Two stacks in one cluster.
    {
        // F1. Stack B declares a claim in stack A's namespace.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "two stacks: destroy A's namespace .destroy(), holding stack B's declared bound claim",
            vec![
                Step::Deploy(vec![
                    dedicated(&a, Some(Pol::Destroy)),
                    obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
                ]),
                Step::DeployAs(
                    format!("{t}b"),
                    vec![obj("files", Some(&a), pvc(&t, "files", None, vec![]), None)],
                ),
                Step::Bind(a.clone(), "files".into()),
            ],
            Op::Destroy,
            "held by stack",
        );
        // F2. Stack B's object names stack A's as owner.
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "two stacks: remove A's ConfigMap, owning stack B's declared ConfigMap",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("parent", Some(&a), cm(&t, "parent", None, vec![]), None)]),
                Step::DeployAs(
                    format!("{t}b"),
                    vec![obj("child", Some(&a), cm(&t, "child", None, vec![]), None)],
                ),
                Step::Patch(
                    "cm".into(),
                    a.clone(),
                    "child".into(),
                    json!({"metadata":{"ownerReferences":[owner("v1","ConfigMap","configmaps",&a,"parent",false)]}}),
                ),
            ],
            Op::Deploy(vec![]),
            "held by stack",
        );
    }

    // G. A stage across three namespaces: one dedicated, two made by
    // hand (a program declares one dedicated namespace).
    {
        let t = book.tag();
        let (a, b, c) = (format!("{t}-a"), format!("{t}-b"), format!("{t}-c"));
        let reader = format!("{t}-reader");
        let binding = |ns: &str| {
            json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding",
                "metadata": meta(&t, "read", Some(ns), owners(vec![owner("rbac.authorization.k8s.io/v1","ClusterRole","clusterroles","-",&reader,false)])),
                "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":reader},
                "subjects":[{"kind":"Group","name":"x","apiGroup":"rbac.authorization.k8s.io"}]})
        };
        book.add(
            "three namespaces, destroy: RoleBindings in each owned by a declared ClusterRole, a claim in the one with the word",
            vec![
                Step::Create(namespace(&t, &b)),
                Step::Create(namespace(&t, &c)),
                Step::Deploy(vec![
                    dedicated(&a, Some(Pol::Destroy)),
                    obj("pa", Some(&a), cm(&t, "page", None, vec![]), None),
                    obj("pb", Some(&b), cm(&t, "page", None, vec![]), None),
                    obj("pc", Some(&c), cm(&t, "page", None, vec![]), None),
                    obj("reader", None, cluster_role(&t, &reader), None),
                ]),
                Step::Create(binding(&a)),
                Step::Create(binding(&b)),
                Step::Create(binding(&c)),
                Step::Create(pvc(&t, "files", Some(&a), vec![])),
                Step::Bind(a.clone(), "files".into()),
            ],
            Op::Destroy,
            "go",
        );
        let t = book.tag();
        let (a, b, c) = (format!("{t}-a"), format!("{t}-b"), format!("{t}-c"));
        let by_a = || vec![owner("v1", "Namespace", "namespaces", "-", &a, false)];
        book.add(
            "three namespaces: remove the dedicated one, objects in the other two owned by it",
            vec![
                Step::Create(namespace(&t, &b)),
                Step::Create(namespace(&t, &c)),
                Step::Deploy(vec![
                    dedicated(&a, None),
                    obj("pa", Some(&a), cm(&t, "page", None, vec![]), None),
                    obj("pb", Some(&b), cm(&t, "page", None, vec![]), None),
                    obj("pc", Some(&c), cm(&t, "page", None, vec![]), None),
                ]),
                Step::Create(cm(&t, "copied", Some(&b), by_a())),
                Step::Create(secret(&t, "copied", &c, by_a())),
            ],
            Op::Deploy(vec![
                obj("pb", Some(&b), cm(&t, "page", None, vec![]), None),
                obj("pc", Some(&c), cm(&t, "page", None, vec![]), None),
            ]),
            "go",
        );
    }

    // H. Replacements.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let n: u32 = t.trim_start_matches('g').parse().unwrap_or(1) % 250 + 1;
        let at = |ip: String| {
            let mut s = selectorless(&t, "db");
            s["spec"]["clusterIP"] = json!(ip);
            s
        };
        book.add(
            "replace selectorless Service (clusterIP change): Endpoints made by hand",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    at(format!("10.96.250.{n}")),
                    None,
                )]),
                Step::Create(endpoints(&t, "db", &a, vec![])),
                Step::Sleep(2),
            ],
            Op::Deploy(vec![obj(
                "db",
                Some(&a),
                at(format!("10.96.251.{n}")),
                None,
            )]),
            "go",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "rename ServiceAccount (replace): token Secret made by hand",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("sa", Some(&a), account(&t, "builder"), None)]),
                Step::Create(token(&t, &a, "builder", vec![])),
                Step::Sleep(2),
            ],
            Op::Deploy(vec![obj("sa", Some(&a), account(&t, "builder2"), None)]),
            "go",
        );
    }

    // I. The cluster changes between a saved plan and its apply.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved removal of ConfigMap: the Secret it owned loses that owner before apply",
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
                    "note",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", false)],
                )),
            ],
            Op::Saved(
                vec![],
                vec![Step::Patch(
                    "secret".into(),
                    a.clone(),
                    "note".into(),
                    json!({"metadata":{"ownerReferences":null}}),
                )],
            ),
            // Less than the review showed means gone already: a Secret that
            // merely stops going stops the apply.
            "which the review showed going with it",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved scale-down 2 to 1 with .destroy(): StatefulSet scaled to 3 by hand before apply",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", "Delete"),
                    Some(Pol::Destroy),
                )]),
            ],
            Op::Saved(
                vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 1, "Retain", "Delete"),
                    Some(Pol::Destroy),
                )],
                vec![
                    kubectl(&["-n", &a, "scale", "statefulset/db", "--replicas=3"]),
                    Step::Patch(
                        "statefulset".into(),
                        a.clone(),
                        "db".into(),
                        super::release_fields("apps/v1"),
                    ),
                    kubectl(&[
                        "-n",
                        &a,
                        "rollout",
                        "status",
                        "statefulset/db",
                        "--timeout=120s",
                    ]),
                ],
            ),
            "would now also delete core/PersistentVolumeClaim/",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved removal of ConfigMap .destroy(): a bound claim made by hand gains it as owner before apply",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("parent", Some(&a), cm(&t, "parent", None, vec![]), Some(Pol::Destroy))]),
                Step::Create(pvc(&t, "files", Some(&a), vec![])),
                Step::Bind(a.clone(), "files".into()),
            ],
            Op::Saved(
                vec![],
                vec![Step::Patch(
                    "pvc".into(),
                    a.clone(),
                    "files".into(),
                    json!({"metadata":{"ownerReferences":[owner("v1","ConfigMap","configmaps",&a,"parent",false)]}}),
                )],
            ),
            "which the review did not show",
        );
    }

    // K. A co-owner that Kubernetes puts in every namespace, which the
    // provider passes over as if it went.
    for (kind, resource, name) in [
        ("ServiceAccount", "serviceaccounts", "default"),
        ("ConfigMap", "configmaps", "kube-root-ca.crt"),
    ] {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            format!("remove ConfigMap: Secret owned by it and by the namespace's {name}"),
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    None,
                )]),
                Step::Sleep(2),
                Step::Create(secret(
                    &t,
                    "both",
                    &a,
                    vec![
                        owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
                        owner("v1", kind, resource, &a, name, false),
                    ],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 5);
    }

    // L. The setups of g47, g68 and g73 to g75 as the original harness
    // wrote them would now deploy; these check two of the changed ones
    // still mean what their names say.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove declared Secret generated .destroy()? no: generated Secret, no word, chain of depth 2 with a claim",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![Decl::Generated {
                    name: "root".into(),
                    ns: a.clone(),
                }]),
                Step::Sleep(1),
                Step::Create(cm(&t, "l0", Some(&a), vec![owner("v1", "Secret", "secrets", &a, "root", false)])),
                Step::Create(pvc(&t, "l1", Some(&a), vec![owner("v1", "ConfigMap", "configmaps", &a, "l0", false)])),
                Step::Bind(a.clone(), "l1".into()),
            ],
            Op::Deploy(vec![]),
            "(the data in it)",
        );
    }

    // M. Adopting a live StatefulSet declared with fewer replicas: a
    // create takes what its write deletes, and nobody asks.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let mut live = stateful_set(&t, "db", 2, "Retain", "Delete");
        live["metadata"]["namespace"] = json!(a);
        book.add(
            "adopt a StatefulSet of 2 made by hand, declared with 1, whenScaled=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(live),
                Step::Patch(
                    "statefulset".into(),
                    a.clone(),
                    "db".into(),
                    super::release_fields("apps/v1"),
                ),
                kubectl(&[
                    "-n",
                    &a,
                    "rollout",
                    "status",
                    "statefulset/db",
                    "--timeout=180s",
                ]),
            ],
            Op::Adopt(vec![obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 1, "Retain", "Delete"),
                None,
            )]),
            "(the data in it)",
        );
        linger(book, 10);
    }

    // N. What the finalizer decision costs an ordinary program: an
    // Ingress a cloud's load balancer controller finalizes.
    for (what, op, ns_word, word) in [
        ("remove a declared Ingress", "remove", None, None),
        (
            "stage destroy, namespace no word, Ingress no word",
            "destroy",
            None,
            None,
        ),
        (
            "stage destroy, namespace no word, Ingress with .destroy()",
            "destroy",
            None,
            Some(Pol::Destroy),
        ),
    ] {
        let t = book.tag();
        let a = format!("{t}-a");
        let ingress = json!({"apiVersion":"networking.k8s.io/v1","kind":"Ingress",
            "metadata": meta(&t, "web", None, Value::Null),
            "spec":{"defaultBackend":{"service":{"name":"web","port":{"number":80}}}}});
        let page = obj("page", Some(&a), cm(&t, "page", None, vec![]), None);
        book.add(
            format!("load balancer finalizer: {what}"),
            vec![
                Step::Deploy(vec![
                    dedicated(&a, ns_word),
                    page.clone(),
                    obj("web", Some(&a), ingress, word),
                ]),
                Step::Patch(
                    "ingress".into(),
                    a.clone(),
                    "web".into(),
                    json!({"metadata":{"finalizers":["ingress.k8s.aws/resources"]}}),
                ),
                // The controller: drops its load balancer (nothing here),
                // then lets the Ingress go.
                Step::Controller(
                    "ingress".into(),
                    a.clone(),
                    "web".into(),
                    "cm".into(),
                    a.clone(),
                    "no-such-thing".into(),
                ),
            ],
            if op == "remove" {
                Op::Deploy(vec![dedicated(&a, ns_word), page])
            } else {
                Op::Destroy
            },
            "go",
        );
    }

    // O. The cluster changes between a deploy's approval and its apply:
    // the update asks again just before it is made.
    for (made, expect) in [(true, "which the plan did not show"), (false, "go")] {
        let t = book.tag();
        let a = format!("{t}-a");
        let note = secret(
            &t,
            "note",
            &a,
            vec![owner(
                "v1",
                "PersistentVolumeClaim",
                "persistentvolumeclaims",
                &a,
                "files-db-1",
                false,
            )],
        );
        let mut setup = vec![
            Step::Create(namespace(&t, &a)),
            Step::Deploy(vec![obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 2, "Retain", "Delete"),
                Some(Pol::Destroy),
            )]),
        ];
        let between = if made {
            vec![vec!["create".to_owned(), note.to_string()]]
        } else {
            setup.push(Step::Create(note));
            vec![vec![
                "-n".to_owned(),
                a.clone(),
                "delete".into(),
                "secret".into(),
                "note".into(),
            ]]
        };
        book.add(
            format!(
                "scale-down 2 to 1 with .destroy(): a Secret owned by the claim {} between approval and apply",
                if made { "made" } else { "deleted" }
            ),
            setup,
            Op::Between(
                vec![obj("db", Some(&a), stateful_set(&t, "db", 1, "Retain", "Delete"), Some(Pol::Destroy))],
                between,
            ),
            expect,
        );
        linger(book, 10);
    }

    // P. A claim declared through an input: not retained by default, so
    // its removal is a plain Delete, and the volume it takes no longer
    // says a loss of its own.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let mut claim = pvc(&t, "files", Some(&a), vec![]);
        claim["metadata"]["namespace"] = json!(a);
        book.add(
            "remove a claim declared through an input (no word): its Delete-reclaim volume",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![Decl::Input {
                    id: "files".into(),
                    json: claim,
                }]),
                Step::Bind(a.clone(), "files".into()),
            ],
            Op::Deploy(vec![]),
            "(the data in it)",
        );
    }

    // Q. A restricted deployer: an owner it may not list is taken for gone.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let g = group(&t);
        book.add(
            "restricted deployer removes ConfigMap A: Secret owned by A and by a Widget it may not list",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(crd(&t, "Widget", "widgets", "Namespaced")),
                established(&t, "widgets"),
                Step::Deploy(vec![obj("parent", Some(&a), cm(&t, "parent", None, vec![]), None)]),
                Step::Create(cr(&t, "Widget", "w", Some(&a), vec![])),
                Step::Create(secret(
                    &t,
                    "both",
                    &a,
                    vec![
                        owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
                        owner(&format!("{g}/v1"), "Widget", &format!("widgets.{g}"), &a, "w", false),
                    ],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        restricted(book, g);
        linger(book, 10);
    }
}
