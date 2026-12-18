//! Scenarios for the scope of the guarantee: a scenario for each row of
//! the table of machinery, that fails if the row is wrong; what other
//! built-in controllers delete on a change to their own object's spec;
//! and what the guide puts outside the guarantee, recorded as such.

use serde_json::{Value, json};

use super::{ALPINE, Book, cm, deployment, meta, namespace, obj, owner, secret, stateful_set};
use crate::{Op, Pol, Step};

fn revised(mut value: Value, revision: &str) -> Value {
    value["spec"]["template"]["metadata"]["annotations"] = json!({ "revision": revision });
    value
}

fn kubectl(args: &[&str]) -> Step {
    Step::Kubectl(args.iter().map(|a| (*a).to_owned()).collect())
}

fn linger(book: &mut Book, seconds: u64) {
    book.all.last_mut().unwrap().linger = seconds;
}

fn daemon_set(tag: &str, name: &str) -> Value {
    let l = json!({"app": name});
    json!({"apiVersion":"apps/v1","kind":"DaemonSet","metadata": meta(tag, name, None, Value::Null),
        "spec":{"revisionHistoryLimit":10,"selector":{"matchLabels":l},
            "template":{"metadata":{"labels":l},"spec":{"terminationGracePeriodSeconds":0,
                "containers":[{"name":"c","image":ALPINE,"command":["sh","-c","trap 'exit 0' TERM; while :; do sleep 0.1; done"]}]}}}})
}

fn lease(tag: &str, name: &str, ns: &str, own: Vec<Value>) -> Value {
    json!({"apiVersion":"coordination.k8s.io/v1","kind":"Lease",
        "metadata": meta(tag, name, Some(ns), Value::Array(own)),
        "spec":{"holderIdentity":"someone"}})
}

pub(super) fn more(book: &mut Book) {
    // A Service with a selector and what serves it: its Endpoints, its
    // EndpointSlice and its cluster IP go with it, as the rows say.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let svc = json!({"apiVersion":"v1","kind":"Service","metadata": meta(&t, "web", None, Value::Null),
            "spec":{"selector":{"app":"web"},"ports":[{"port":80,"targetPort":8080}]}});
        book.add(
            "remove a Service with a selector and its Deployment: Endpoints, EndpointSlice and IPAddress",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("web", Some(&a), deployment(&t, "web", false, "x"), None),
                    obj("svc", Some(&a), svc, None),
                ]),
                Step::Until(vec![
                    "-n".into(),
                    a.clone(),
                    "get".into(),
                    "endpointslices".into(),
                    "-l".into(),
                    "kubernetes.io/service-name=web".into(),
                    "-o".into(),
                    "jsonpath={.items[0].endpoints[0].addresses[0]}".into(),
                ]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 5);
    }

    // A Lease a declared ConfigMap controls, and one it only owns: the
    // first is machinery by its controller owner reference, the second is
    // named.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "remove ConfigMap: a Lease it controls and a Lease it owns",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    None,
                )]),
                Step::Create(lease(
                    &t,
                    "controlled",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", true)],
                )),
                Step::Create(lease(
                    &t,
                    "owned",
                    &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", false)],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 5);
    }

    // A StatefulSet's history: the controller deletes the revisions of
    // its template beyond its limit, with what names them as owner.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let set = |revision: &str, limit: u32| {
            let mut set = revised(stateful_set(&t, "db", 1, "Retain", "Retain"), revision);
            set["spec"]["revisionHistoryLimit"] = json!(limit);
            set
        };
        book.add(
            "update: StatefulSet history limit to 0 after two template changes: the oldest revision owning a Secret",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("db", Some(&a), set("1", 10), Some(Pol::Destroy))]),
                Step::Deploy(vec![obj("db", Some(&a), set("2", 10), Some(Pol::Destroy))]),
                Step::Deploy(vec![obj("db", Some(&a), set("3", 10), Some(Pol::Destroy))]),
                Step::OwnedByOldest(
                    a.clone(),
                    "controllerrevisions".into(),
                    "apps/v1".into(),
                    "ControllerRevision".into(),
                    secret(&t, "revision-note", &a, vec![]),
                ),
            ],
            Op::Deploy(vec![obj("db", Some(&a), set("3", 0), Some(Pol::Destroy))]),
            "go",
        );
        linger(book, 10);
    }

    // A DaemonSet's history, likewise.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let set = |revision: &str, limit: u32| {
            let mut set = revised(daemon_set(&t, "agent"), revision);
            set["spec"]["revisionHistoryLimit"] = json!(limit);
            set
        };
        book.add(
            "update: DaemonSet history limit to 0 after two template changes: the oldest revision owning a Secret",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("agent", Some(&a), set("1", 10), None)]),
                Step::Deploy(vec![obj("agent", Some(&a), set("2", 10), None)]),
                Step::Deploy(vec![obj("agent", Some(&a), set("3", 10), None)]),
                Step::OwnedByOldest(
                    a.clone(),
                    "controllerrevisions".into(),
                    "apps/v1".into(),
                    "ControllerRevision".into(),
                    secret(&t, "revision-note", &a, vec![]),
                ),
            ],
            Op::Deploy(vec![obj("agent", Some(&a), set("3", 0), None)]),
            "go",
        );
        linger(book, 10);
    }

    // A Deployment at its history limit: a template change makes one more
    // old ReplicaSet, and the oldest goes once the rollout is done.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let web = |revision: &str| {
            let mut web = revised(deployment(&t, "web", false, "x"), revision);
            web["spec"]["revisionHistoryLimit"] = json!(1);
            web
        };
        book.add(
            "update a Deployment's template at its history limit of 1: the oldest ReplicaSet owning a Secret",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("web", Some(&a), web("1"), None)]),
                Step::OwnedByOldest(
                    a.clone(),
                    "rs".into(),
                    "apps/v1".into(),
                    "ReplicaSet".into(),
                    secret(&t, "rs-note", &a, vec![]),
                ),
                Step::Deploy(vec![obj("web", Some(&a), web("2"), None)]),
            ],
            Op::Deploy(vec![obj("web", Some(&a), web("3"), None)]),
            "go",
        );
        linger(book, 10);
    }

    // An autoscaler whose most is lowered below its StatefulSet's
    // replicas, with the word on the autoscaler: the claim and its data go,
    // named under the autoscaler.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let hpa = |most: u32| {
            json!({"apiVersion":"autoscaling/v2","kind":"HorizontalPodAutoscaler",
                "metadata": meta(&t, "db", None, Value::Null),
                "spec":{"scaleTargetRef":{"apiVersion":"apps/v1","kind":"StatefulSet","name":"db"},
                    "minReplicas":1,"maxReplicas":most,
                    "metrics":[{"type":"Resource","resource":{"name":"cpu",
                        "target":{"type":"Utilization","averageUtilization":50}}}]}})
        };
        let mut set = stateful_set(&t, "db", 2, "Retain", "Delete");
        set["spec"].as_object_mut().unwrap().remove("replicas");
        book.add(
            "update HPA maxReplicas 2 to 1 on a StatefulSet of 2, whenScaled=Delete, with .destroy() on the HPA",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("db", Some(&a), set.clone(), None)]),
                kubectl(&["-n", &a, "scale", "statefulset/db", "--replicas=2"]),
                kubectl(&["-n", &a, "rollout", "status", "statefulset/db", "--timeout=120s"]),
                Step::Deploy(vec![
                    obj("db", Some(&a), set.clone(), None),
                    obj("scaler", Some(&a), hpa(2), None),
                ]),
            ],
            Op::Deploy(vec![
                obj("db", Some(&a), set, None),
                obj("scaler", Some(&a), hpa(1), Some(Pol::Destroy)),
            ]),
            "go",
        );
        linger(book, 45);
    }

    // A finished Job given a time to live that ends later: its controller
    // deletes the Job itself then, which the program declares.
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let mut ttl = super::job(&t, "run", "x");
        ttl["spec"]["ttlSecondsAfterFinished"] = json!(3600);
        book.add(
            "update: finished Job gains ttlSecondsAfterFinished 3600",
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
            ],
            Op::Deploy(vec![obj("run", Some(&a), ttl, None)]),
            "ttl 3600",
        );
    }

    {
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "roll out a Deployment while deleting a ConfigMap: contrast the Secret each owns",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("web", Some(&a), deployment(&t, "web", false, "x"), None),
                    obj("parent", Some(&a), cm(&t, "parent", None, vec![]), None),
                ]),
                Step::Create(secret(
                    &t,
                    "declared-route",
                    &a,
                    vec![super::owner(
                        "v1",
                        "ConfigMap",
                        "configmaps",
                        &a,
                        "parent",
                        false,
                    )],
                )),
                Step::OwnedByFirst(
                    a.clone(),
                    "pods".into(),
                    "v1".into(),
                    "Pod".into(),
                    secret(&t, "pod-note", &a, vec![]),
                ),
            ],
            Op::Deploy(vec![obj(
                "web",
                Some(&a),
                revised(deployment(&t, "web", false, "x"), "2"),
                None,
            )]),
            "go",
        );
        linger(book, 10);
    }
}
