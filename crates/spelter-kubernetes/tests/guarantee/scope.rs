//! Scenarios for the scope of the guarantee: a scenario for each row of
//! the table of machinery, that fails if the row is wrong; what other
//! built-in controllers delete on a change to their own object's spec;
//! and what the guide puts outside the guarantee, recorded as such.

use serde_json::{Value, json};

use super::{
    Book, declared_map, deploy_one, deployment, first_owner, kubectl, linger, meta, namespace, obj,
    owner, revised, secret, stateful_set, write_one,
};
use crate::{Op, Pol, Step};

fn lease(tag: &str, name: &str, ns: &str, own: Vec<Value>) -> Value {
    json!({"apiVersion":"coordination.k8s.io/v1","kind":"Lease",
        "metadata": meta(tag, name, Some(ns), Value::Array(own)),
        "spec":{"holderIdentity":"someone"}})
}

pub(super) fn more(book: &mut Book) {
    // A Service with a selector and what serves it: its Endpoints, its
    // EndpointSlice and its cluster IP go with it, as the rows say.
    {
        let (t, a) = book.names();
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
        let (t, a) = book.names();
        book.add(
            "remove ConfigMap: a Lease it controls and a Lease it owns",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![declared_map(&t, &a, "parent")]),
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

    book.next = 152;
    // An autoscaler whose most is lowered below its StatefulSet's
    // replicas, with the word on the autoscaler: the claim and its data go,
    // named under the autoscaler.
    {
        let (t, a) = book.names();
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
                deploy_one("db", &a, set.clone()),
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

    book.next = 154;
    {
        let (t, a) = book.names();
        book.add(
            "roll out a Deployment while deleting a ConfigMap: contrast the Secret each owns",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("web", Some(&a), deployment(&t, "web", false, "x"), None),
                    declared_map(&t, &a, "parent"),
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
                Step::Create(secret(
                    &t,
                    "pod-note",
                    &a,
                    vec![first_owner(&a, "pods", "v1", "Pod")],
                )),
            ],
            write_one("web", &a, revised(deployment(&t, "web", false, "x"), "2")),
            "go",
        );
        linger(book, 10);
    }
}
