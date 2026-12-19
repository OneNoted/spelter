use serde_json::{Value, json};

use super::{
    ALPINE, Book, cm, cr, crd, declared_map, dedicated, deploy_one, deployment, established, group,
    kubectl, linger, meta, namespace, obj, owner, pvc, revised, secret, stateful_set, write_one,
};
use crate::{Decl, Op, Pol, Step};

const IDLE: &str = "trap 'exit 0' TERM; while :; do sleep 0.1; done";

fn until(args: &[&str]) -> Step {
    Step::Until(args.iter().map(|a| (*a).to_owned()).collect())
}

fn restricted(book: &mut Book, group: &str) {
    book.all.last_mut().unwrap().deployer = Some(group.to_owned());
}

fn labelled(tag: &str, name: &str, ns: Option<&str>, labels: Value) -> Value {
    let mut m = meta(tag, name, ns, Value::Null);
    for (k, v) in labels.as_object().unwrap() {
        m["labels"][k] = v.clone();
    }
    m
}

fn bare_pod(tag: &str, name: &str, ns: &str, labels: Value) -> Value {
    json!({"apiVersion":"v1","kind":"Pod","metadata": labelled(tag, name, Some(ns), labels),
        "spec":{"terminationGracePeriodSeconds":0,"automountServiceAccountToken":false,
            "containers":[{"name":"c","image":ALPINE,"command":["sh","-c",IDLE]}]}})
}

fn replica_set(
    tag: &str,
    name: &str,
    ns: Option<&str>,
    replicas: u32,
    labels: Value,
    revision: &str,
) -> Value {
    json!({"apiVersion":"apps/v1","kind":"ReplicaSet","metadata": labelled(tag, name, ns, labels.clone()),
        "spec":{"replicas":replicas,"selector":{"matchLabels":labels},
            "template":{"metadata":{"labels":labels,"annotations":{"revision":revision}},
                "spec":{"terminationGracePeriodSeconds":0,
                    "containers":[{"name":"c","image":ALPINE,"command":["sh","-c",IDLE]}]}}}})
}

fn daemon_set(
    tag: &str,
    name: &str,
    ns: Option<&str>,
    limit: Option<u32>,
    revision: &str,
) -> Value {
    let l = json!({"app": name});
    let mut set = json!({"apiVersion":"apps/v1","kind":"DaemonSet","metadata": meta(tag, name, ns, Value::Null),
        "spec":{"selector":{"matchLabels":l},
            "template":{"metadata":{"labels":l,"annotations":{"revision":revision}},
                "spec":{"terminationGracePeriodSeconds":0,
                "containers":[{"name":"c","image":ALPINE,"command":["sh","-c",IDLE]}]}}}});
    if let Some(limit) = limit {
        set["spec"]["revisionHistoryLimit"] = json!(limit);
    }
    set
}

fn cron_job(tag: &str, name: &str, ns: Option<&str>, kept: Option<u32>) -> Value {
    let mut cron = json!({"apiVersion":"batch/v1","kind":"CronJob","metadata": meta(tag, name, ns, Value::Null),
        "spec":{"schedule":"0 0 1 1 *",
            "jobTemplate":{"spec":{"backoffLimit":0,"template":{"spec":{"restartPolicy":"Never",
                "terminationGracePeriodSeconds":0,
                "containers":[{"name":"c","image":ALPINE,"command":["echo","x"]}]}}}}}});
    if let Some(kept) = kept {
        cron["spec"]["successfulJobsHistoryLimit"] = json!(kept);
    }
    cron
}

fn job(tag: &str, name: &str, ns: Option<&str>, seconds: u32) -> Value {
    json!({"apiVersion":"batch/v1","kind":"Job","metadata": meta(tag, name, ns, Value::Null),
        "spec":{"backoffLimit":0,"template":{"spec":{"restartPolicy":"Never","terminationGracePeriodSeconds":0,
            "containers":[{"name":"c","image":ALPINE,"command":["sleep",seconds.to_string()]}]}}}})
}

fn hpa(tag: &str, name: &str, kind: &str, target: &str, most: u32) -> Value {
    json!({"apiVersion":"autoscaling/v2","kind":"HorizontalPodAutoscaler",
        "metadata": meta(tag, name, None, Value::Null),
        "spec":{"scaleTargetRef":{"apiVersion":"apps/v1","kind":kind,"name":target},
            "minReplicas":1,"maxReplicas":most,
            "metrics":[{"type":"Resource","resource":{"name":"cpu",
                "target":{"type":"Utilization","averageUtilization":50}}}]}})
}

fn chart_dir() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/guarantee/chart-db")
        .display()
        .to_string()
}

pub(super) fn more(book: &mut Book) {
    {
        let (t, a) = book.names();
        let mut web = deployment(&t, "web", false, "x");
        web["spec"]["revisionHistoryLimit"] = json!(0);
        book.add(
            "create Deployment (history limit 0) over an orphan ReplicaSet its selector matches, owning a Secret",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(replica_set(&t, "web-old", Some(&a), 1, json!({"app":"web","tier":"x"}), "old")),
                Step::Create(secret(&t, "rs-note", &a,
                    vec![owner("apps/v1", "ReplicaSet", "replicasets", &a, "web-old", false)])),
                Step::Sleep(3),
            ],
            write_one("web", &a, web),
            "go",
        );
        linger(book, 20);
        let (t, a) = book.names();
        let mut setup = vec![Step::Create(namespace(&t, &a))];
        for i in 0..3 {
            setup.push(Step::Create(bare_pod(
                &t,
                &format!("extra-{i}"),
                &a,
                json!({"app":"extra"}),
            )));
        }
        setup.push(until(&[
            "-n",
            &a,
            "wait",
            "--for=condition=Ready",
            "pod/extra-0",
            "pod/extra-1",
            "pod/extra-2",
            "--timeout=5s",
        ]));
        book.add(
            "create ReplicaSet of 1 whose selector matches three bare pods made by hand",
            setup,
            write_one(
                "extra",
                &a,
                replica_set(&t, "extra", None, 1, json!({"app":"extra"}), "1"),
            ),
            "go",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.add(
            "create StatefulSet of 1 while a bare pod db-2 made by hand matches its selector",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(bare_pod(&t, "db-2", &a, json!({"app":"db"}))),
                until(&[
                    "-n",
                    &a,
                    "wait",
                    "--for=condition=Ready",
                    "pod/db-2",
                    "--timeout=5s",
                ]),
            ],
            write_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Retain")),
            "go",
        );
        linger(book, 15);
    }

    {
        let (t, a) = book.names();
        let live = |revision: &str| {
            let mut web = revised(deployment(&t, "web", false, "x"), revision);
            web["metadata"]["namespace"] = json!(a);
            web["spec"]["revisionHistoryLimit"] = json!(1);
            web
        };
        let mut adopted = revised(deployment(&t, "web", false, "x"), "2");
        adopted["spec"]["revisionHistoryLimit"] = json!(1);
        adopted["spec"]["template"]["metadata"]["annotations"]["adopted"] = json!("yes");
        book.add(
            "adopt a Deployment made by hand at its history limit of 1, with a new template annotation: the oldest ReplicaSet owning a Secret",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(live("1")),
                kubectl(&["-n", &a, "rollout", "status", "deployment/web", "--timeout=120s"]),
                Step::OwnedByOldest(a.clone(), "rs".into(), "apps/v1".into(), "ReplicaSet".into(),
                    secret(&t, "rs-note", &a, vec![])),
                Step::Patch("deployment".into(), a.clone(), "web".into(),
                    json!({"spec":{"template":{"metadata":{"annotations":{"revision":"2"}}}}})),
                kubectl(&["-n", &a, "rollout", "status", "deployment/web", "--timeout=120s"]),
            ],
            Op::Adopt(vec![obj("web", Some(&a), adopted, None)]),
            "go",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.add(
            "adopt a DaemonSet made by hand at its history limit of 1, with a new template annotation: the oldest revision owning a Secret",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(daemon_set(&t, "agent", Some(&a), Some(1), "1")),
                kubectl(&["-n", &a, "rollout", "status", "daemonset/agent", "--timeout=120s"]),
                Step::Patch("daemonset".into(), a.clone(), "agent".into(),
                    json!({"spec":{"template":{"metadata":{"annotations":{"revision":"2"}}}}})),
                kubectl(&["-n", &a, "rollout", "status", "daemonset/agent", "--timeout=120s"]),
                Step::OwnedByOldest(a.clone(), "controllerrevisions".into(), "apps/v1".into(),
                    "ControllerRevision".into(), secret(&t, "revision-note", &a, vec![])),
            ],
            Op::Adopt(vec![obj("agent", Some(&a), {
                let mut set = daemon_set(&t, "agent", None, Some(1), "2");
                set["spec"]["template"]["metadata"]["annotations"]["adopted"] = json!("yes");
                set
            }, None)]),
            "go",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.add(
            "adopt a CronJob made by hand, history limit 3 to 0: its finished Job and a Secret that Job owns",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(cron_job(&t, "nightly", Some(&a), None)),
                Step::Patch("cronjob".into(),a.clone(),"nightly".into(),super::release_fields("batch/v1")),
                kubectl(&["-n", &a, "create", "job", "run1", "--from=cronjob/nightly"]),
                kubectl(&["-n", &a, "wait", "--for=condition=complete", "job/run1", "--timeout=120s"]),
                Step::Create(secret(&t, "note", &a,
                    vec![owner("batch/v1", "Job", "jobs", &a, "run1", false)])),
            ],
            Op::Adopt(vec![obj("nightly", Some(&a), cron_job(&t, "nightly", None, Some(0)), None)]),
            "go",
        );
        linger(book, 15);
        let (t, a) = book.names();
        let mut ttl = job(&t, "run", None, 1);
        ttl["spec"]["ttlSecondsAfterFinished"] = json!(0);
        book.add(
            "Job whose create was interrupted, finished, then given ttlSecondsAfterFinished 0",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::DeployInterrupted(
                    vec![obj("run", Some(&a), job(&t, "run", None, 1), None)],
                    1500,
                ),
                until(&[
                    "-n",
                    &a,
                    "wait",
                    "--for=condition=complete",
                    "job/run",
                    "--timeout=5s",
                ]),
            ],
            write_one("run", &a, ttl),
            "ttl 0",
        );
        linger(book, 10);
    }

    {
        let (t, a) = book.names();
        let mut ttl = job(&t, "migrate", None, 1);
        ttl["spec"]["ttlSecondsAfterFinished"] = json!(0);
        book.add(
            "create a Job with ttlSecondsAfterFinished 0 (an ordinary migration Job)",
            vec![Step::Create(namespace(&t, &a))],
            write_one("migrate", &a, ttl),
            "ttl 0",
        );
        linger(book, 15);
        let (t, a) = book.names();
        let mut ttl = job(&t, "run", None, 8);
        ttl["spec"]["ttlSecondsAfterFinished"] = json!(0);
        book.add(
            "update: running Job gains ttlSecondsAfterFinished 0",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::DeployInterrupted(
                    vec![obj("run", Some(&a), job(&t, "run", None, 8), None)],
                    1500,
                ),
                until(&[
                    "-n",
                    &a,
                    "get",
                    "pod",
                    "-l",
                    "job-name=run",
                    "-o",
                    "jsonpath={.items[0].status.phase}",
                ]),
            ],
            write_one("run", &a, ttl),
            "ttl 0",
        );
        linger(book, 20);
        let (t, a) = book.names();
        let with = |seconds: u32| {
            let mut ttl = job(&t, "run", None, 1);
            ttl["spec"]["ttlSecondsAfterFinished"] = json!(seconds);
            ttl
        };
        book.add(
            "update: finished Job's ttlSecondsAfterFinished 3600 to 7200",
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("run", &a, with(3600)),
                kubectl(&[
                    "-n",
                    &a,
                    "wait",
                    "--for=condition=complete",
                    "job/run",
                    "--timeout=120s",
                ]),
            ],
            write_one("run", &a, with(7200)),
            "ttl 7200",
        );
    }

    {
        let (t, a) = book.names();
        let mut free = stateful_set(&t, "db", 3, "Retain", "Delete");
        free["spec"].as_object_mut().unwrap().remove("replicas");
        book.add(
            "update: StatefulSet of 3 drops replicas from the program, whenScaled=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("db", &a, stateful_set(&t, "db", 3, "Retain", "Delete")),
            ],
            write_one("db", &a, free),
            "(the data in it)",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.add(
            "update: whenScaled Retain to Delete, claims of ordinals 1 and 2 left from an earlier scale-down",
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("db", &a, stateful_set(&t, "db", 3, "Retain", "Retain")),
                deploy_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Retain")),
                until(&["-n", &a, "wait", "--for=delete", "pod/db-1", "pod/db-2", "--timeout=5s"]),
            ],
            write_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Delete")),
            "go",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.add(
            "update: whenScaled Retain to Delete and 2 to 1 in one write, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("db", &a, stateful_set(&t, "db", 2, "Retain", "Retain")),
            ],
            write_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Delete")),
            "(the data in it)",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.add(
            "update: whenScaled Delete to Retain and 2 to 1 in one write, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("db", &a, stateful_set(&t, "db", 2, "Retain", "Delete")),
            ],
            write_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Retain")),
            "go",
        );
        linger(book, 15);
        replace_set(book, "Retain", "Retain");
        let (t, a) = book.names();
        let mut bigger = stateful_set(&t, "db", 1, "Delete", "Retain");
        bigger["spec"]["volumeClaimTemplates"][0]["spec"]["resources"]["requests"]["storage"] =
            json!("2Mi");
        book.add(
            "update: StatefulSet claim template 1Mi to 2Mi, whenDeleted=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("db", &a, stateful_set(&t, "db", 1, "Delete", "Retain")),
            ],
            write_one("db", &a, bigger),
            "cannot change volumeClaimTemplates in place",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.add(
            "update a Deployment's template: a bound claim owned by its pod, Delete reclaim, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("web", &a, deployment(&t, "web", false, "x")),
                kubectl(&["-n", &a, "rollout", "status", "deployment/web", "--timeout=120s"]),
                Step::OwnedByFirst(a.clone(), "pods".into(), "v1".into(), "Pod".into(),
                    pvc(&t, "cache", Some(&a), vec![])),
                Step::Bind(a.clone(), "cache".into()),
            ],
            write_one("web", &a, revised(deployment(&t, "web", false, "x"), "2")),
            "go",
        );
        linger(book, 15);
        let (t, a) = book.names();
        let mut suspended = job(&t, "run", None, 600);
        suspended["spec"]["suspend"] = json!(true);
        book.add(
            "update: suspend a running Job: a Secret owned by its pod",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::DeployInterrupted(
                    vec![obj("run", Some(&a), job(&t, "run", None, 600), None)],
                    1500,
                ),
                until(&[
                    "-n",
                    &a,
                    "wait",
                    "--for=condition=Ready",
                    "pod",
                    "-l",
                    "job-name=run",
                    "--timeout=5s",
                ]),
                Step::OwnedByFirst(
                    a.clone(),
                    "pods".into(),
                    "v1".into(),
                    "Pod".into(),
                    secret(&t, "pod-note", &a, vec![]),
                ),
            ],
            write_one("run", &a, suspended),
            "go",
        );
        linger(book, 15);
    }

    {
        let (t, a) = book.names();
        let mut set = stateful_set(&t, "db", 3, "Retain", "Delete");
        set["spec"]["podManagementPolicy"] = json!("Parallel");
        book.add(
            "create a StatefulSet of 3 (Parallel, whenScaled=Delete) and an HPA of most 1 in one deploy, no word",
            vec![Step::Create(namespace(&t, &a))],
            Op::Deploy(vec![
                obj("db", Some(&a), set, None),
                obj("scaler", Some(&a), hpa(&t, "db", "StatefulSet", "db", 1), None),
            ]),
            "which the plan did not show",
        );
        book.all.last_mut().unwrap().bound = Some((3, false));
        let (t, a) = book.names();
        book.add(
            "update HPA scaleTargetRef from a Deployment to a StatefulSet of 2, most 1, whenScaled=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("web", Some(&a), deployment(&t, "web", false, "x"), None),
                    obj("db", Some(&a), stateful_set(&t, "db", 2, "Retain", "Delete"), None),
                    obj("scaler", Some(&a), hpa(&t, "scaler", "Deployment", "web", 1), None),
                ]),
            ],
            Op::Deploy(vec![
                obj("web", Some(&a), deployment(&t, "web", false, "x"), None),
                obj("db", Some(&a), stateful_set(&t, "db", 2, "Retain", "Delete"), None),
                obj("scaler", Some(&a), hpa(&t, "scaler", "StatefulSet", "db", 1), None),
            ]),
            "(the data in it)",
        );
        linger(book, 45);
        enum Scalers {
            V1,
            V2,
            Pair,
        }
        for (scalers, name, expected, seconds) in [
            (
                Scalers::V1,
                "create autoscaling/v1 HPA of most 1 on a StatefulSet of 2, whenScaled=Delete, no word",
                "(the data in it)",
                45,
            ),
            (
                Scalers::V2,
                "create HPA of most 2 on a StatefulSet of 2, whenScaled=Delete, no word",
                "go",
                30,
            ),
            (
                Scalers::Pair,
                "create two HPAs on a StatefulSet of 2, most 2 with .destroy() and most 1 without",
                "(the data in it)",
                45,
            ),
        ] {
            let (t, a) = book.names();
            let db = obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 2, "Retain", "Delete"),
                None,
            );
            let mut writes = vec![db.clone()];
            let scaler = |id: &str, name: &str, count, policy| {
                obj(
                    id,
                    Some(&a),
                    hpa(&t, name, "StatefulSet", "db", count),
                    policy,
                )
            };
            match scalers {
                Scalers::V1 => {
                    let v1 = json!({"apiVersion":"autoscaling/v1","kind":"HorizontalPodAutoscaler",
                        "metadata": meta(&t, "db", None, Value::Null),
                        "spec":{"scaleTargetRef":{"apiVersion":"apps/v1","kind":"StatefulSet","name":"db"},
                            "minReplicas":1,"maxReplicas":1,"targetCPUUtilizationPercentage":50}});
                    writes.push(obj("scaler", Some(&a), v1, None));
                }
                Scalers::V2 => writes.push(scaler("scaler", "db", 2, None)),
                Scalers::Pair => {
                    writes.push(scaler("wide", "wide", 2, Some(Pol::Destroy)));
                    writes.push(scaler("narrow", "narrow", 1, None));
                }
            }
            book.add(
                name,
                vec![Step::Create(namespace(&t, &a)), Step::Deploy(vec![db])],
                Op::Deploy(writes),
                expected,
            );
            linger(book, seconds);
        }
    }

    {
        let (t, a) = book.names();
        let mut two = crd(&t, "Widget", "widgets", "Namespaced");
        two["spec"]["versions"] = json!([
            {"name":"v1","served":true,"storage":false,"schema":{"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}},
            {"name":"v2","served":true,"storage":true,"schema":{"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}
        ]);
        two["spec"]["conversion"] = json!({"strategy":"Webhook","webhook":{"conversionReviewVersions":["v1"],
            "clientConfig":{"service":{"namespace":a,"name":"missing","path":"/convert","port":443}}}});
        let mut w = cr(&t, "Widget", "w", Some(&a), vec![]);
        w["apiVersion"] = json!(format!("{}/v2", group(&t)));
        book.add(
            "remove ConfigMap: in its namespace, Widgets of a definition naming a conversion webhook that is down",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(two),
                established(&t, "widgets"),
                Step::Create(w),
                Step::Deploy(vec![declared_map(&t, &a, "page")]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        let (t, a) = book.names();
        let mut two = crd(&t, "Widget", "widgets", "Namespaced");
        two["spec"]["versions"] = json!([
            {"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}},
            {"name":"v2","served":true,"storage":false,"schema":{"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}
        ]);
        book.add(
            "remove ConfigMap: a Widget it owns, of a definition serving v1 and v2",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(two),
                established(&t, "widgets"),
                Step::Deploy(vec![declared_map(&t, &a, "parent")]),
                Step::Create(cr(
                    &t,
                    "Widget",
                    "w",
                    Some(&a),
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", false)],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 10);
        for age in [45u64, 70] {
            let (t, a) = book.names();
            book.add(
                format!("namespace no word: cluster-scoped custom resource of a kind defined {age}s before, owned by the namespace"),
                vec![
                    Step::Deploy(vec![
                        dedicated(&a, None),
                        declared_map(&t, &a, "page"),
                    ]),
                    Step::Create(crd(&t, "Tenant", "tenants", "Cluster")),
                    established(&t, "tenants"),
                    Step::Create(cr(&t, "Tenant", &format!("{t}-acme"), None,
                        vec![owner("v1", "Namespace", "namespaces", "-", &a, false)])),
                    Step::Sleep(age),
                ],
                Op::Destroy,
                "go",
            );
            linger(book, 40);
        }
        let (t, a) = book.names();
        book.add(
            "restricted deployer that may not read definitions: namespace no word, cluster-scoped custom resource of a kind defined just before, owned by the namespace",
            vec![
                Step::Create(crd(&t, "Tenant", "tenants", "Cluster")),
                established(&t, "tenants"),
                Step::Deploy(vec![
                    dedicated(&a, None),
                    declared_map(&t, &a, "page"),
                ]),
                Step::Create(cr(&t, "Tenant", &format!("{t}-acme"), None,
                    vec![owner("v1", "Namespace", "namespaces", "-", &a, false)])),
            ],
            Op::Destroy,
            "go",
        );
        restricted(book, "apiextensions.k8s.io");
        linger(book, 70);
        let (t, a) = book.names();
        book.add(
            "restricted deployer that may not list pods removes a Deployment",
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("web", &a, deployment(&t, "web", false, "x")),
                kubectl(&[
                    "-n",
                    &a,
                    "rollout",
                    "status",
                    "deployment/web",
                    "--timeout=120s",
                ]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        restricted(book, "=pods");
        linger(book, 15);
        let (t, a) = book.names();
        book.add(
            "remove a young declared CRD with .destroy(): its custom resource owns a Secret",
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
                Step::Create(secret(
                    &t,
                    "note",
                    &a,
                    vec![owner(
                        &format!("{}/v1", group(&t)),
                        "Widget",
                        &format!("widgets.{}", group(&t)),
                        &a,
                        "w",
                        false,
                    )],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 40);
    }

    {
        let t = book.tag();
        let (a, b) = (format!("{t}-a"), format!("{t}-b"));
        let reader = format!("{t}-reader");
        let role = json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole",
            "metadata": meta(&t, &reader, None, Value::Null),
            "rules":[{"apiGroups":[""],"resources":["configmaps"],"verbs":["get"]}]});
        let by_role = || {
            owner(
                "rbac.authorization.k8s.io/v1",
                "ClusterRole",
                "clusterroles",
                "-",
                &reader,
                true,
            )
        };
        book.add(
            "remove ClusterRole: Secrets in two namespaces it controls, blockOwnerDeletion",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Create(namespace(&t, &b)),
                Step::Deploy(vec![obj("reader", None, role, None)]),
                Step::Create(secret(&t, "one", &a, vec![by_role()])),
                Step::Create(secret(&t, "two", &b, vec![by_role()])),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 10);
    }

    {
        let (t, a) = book.names();
        book.add(
            "two stages: remove this stage's ConfigMap, owning the other stage's declared ConfigMap",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("parent", Some(&a), cm(&t, "parent", None, vec![]), Some(Pol::Destroy))]),
                Step::DeployStage("other".into(), vec![declared_map(&t, &a, "theirs")]),
                Step::Patch("cm".into(), a.clone(), "theirs".into(), json!({"metadata":{"ownerReferences":[
                    owner("v1", "ConfigMap", "configmaps", &a, "parent", false)]}})),
            ],
            Op::Deploy(vec![]),
            "held by stack",
        );
        linger(book, 5);
        let (t, a) = book.names();
        book.add(
            "two stacks: A's StatefulSet scale-down 2 to 1 with .destroy() takes stack B's declared claim files-db-1",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::DeployAs(format!("{t}b"), vec![obj("claim", Some(&a), pvc(&t, "files-db-1", None, vec![]), None)]),
                Step::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 2, "Retain", "Delete"), Some(Pol::Destroy))]),
                kubectl(&["-n", &a, "rollout", "status", "statefulset/db", "--timeout=180s"]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 1, "Retain", "Delete"), Some(Pol::Destroy))]),
            "held by stack",
        );
        linger(book, 15);
    }

    {
        let parent_and = |t: &str, a: &str| {
            vec![
                Step::Create(namespace(t, a)),
                Step::Deploy(vec![obj(
                    "parent",
                    Some(a),
                    cm(t, "parent", None, vec![]),
                    None,
                )]),
                Step::Create(secret(
                    t,
                    "note",
                    a,
                    vec![owner("v1", "ConfigMap", "configmaps", a, "parent", false)],
                )),
            ]
        };
        let (t, a) = book.names();
        book.add(
            "saved removal of ConfigMap: its Secret is deleted and made again, still owned by it, before apply",
            parent_and(&t, &a),
            Op::Saved(vec![], vec![
                kubectl(&["-n", &a, "delete", "secret", "note"]),
                Step::Create(secret(&t, "note", &a,
                    vec![owner("v1", "ConfigMap", "configmaps", &a, "parent", false)])),
            ]),
            "go",
        );
        let (t, a) = book.names();
        book.add(
            "saved removal of ConfigMap: its Secret is deleted and made again, not owned, before apply",
            parent_and(&t, &a),
            Op::Saved(vec![], vec![
                kubectl(&["-n", &a, "delete", "secret", "note"]),
                Step::Create(secret(&t, "note", &a, vec![])),
            ]),
            "which the review showed going with it",
        );
        let (t, a) = book.names();
        let mut setup = parent_and(&t, &a);
        setup.insert(
            1,
            Step::Deploy(vec![
                declared_map(&t, &a, "parent"),
                declared_map(&t, &a, "keep"),
            ]),
        );
        setup.remove(2);
        book.add(
            "saved removal of ConfigMap: its Secret gains a second owner the plan keeps before apply",
            setup,
            Op::Saved(vec![declared_map(&t, &a, "keep")], vec![
                Step::Patch("secret".into(), a.clone(), "note".into(), json!({"metadata":{"ownerReferences":[
                    owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
                    owner("v1", "ConfigMap", "configmaps", &a, "keep", false)]}})),
            ]),
            "which the review showed going with it",
        );
        let (t, a) = book.names();
        book.add(
            "saved removal of ConfigMap: a Secret it shares with a kept ConfigMap loses the kept owner before apply",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    declared_map(&t, &a, "parent"),
                    declared_map(&t, &a, "keep"),
                ]),
                Step::Create(secret(&t, "note", &a, vec![
                    owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
                    owner("v1", "ConfigMap", "configmaps", &a, "keep", false)])),
            ],
            Op::Saved(vec![declared_map(&t, &a, "keep")], vec![
                Step::Patch("secret".into(), a.clone(), "note".into(), json!({"metadata":{"ownerReferences":[
                    owner("v1", "ConfigMap", "configmaps", &a, "parent", false)]}})),
            ]),
            "which the review did not show",
        );
        let (t, a) = book.names();
        book.add(
            "saved destroy of namespace .destroy(): a ConfigMap appears before apply",
            vec![Step::Deploy(vec![
                dedicated(&a, Some(Pol::Destroy)),
                declared_map(&t, &a, "page"),
            ])],
            Op::SavedDestroy(vec![Step::Create(cm(&t, "late", Some(&a), vec![]))]),
            "which the review did not show",
        );
        let (t, a) = book.names();
        book.add(
            "saved scale-down 2 to 1 with .destroy(): the claim it takes is being deleted before apply",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 2, "Retain", "Delete"), Some(Pol::Destroy))]),
                kubectl(&["-n", &a, "rollout", "status", "statefulset/db", "--timeout=180s"]),
            ],
            Op::Saved(
                vec![obj("db", Some(&a), stateful_set(&t, "db", 1, "Retain", "Delete"), Some(Pol::Destroy))],
                vec![kubectl(&["-n", &a, "delete", "pvc", "files-db-1", "--wait=false"])],
            ),
            "would now leave core/PersistentVolume/-/",
        );
        linger(book, 15);
    }

    {
        let (t, a) = book.names();
        let chart = |replicas: u32| Decl::Chart {
            id: "db".into(),
            ns: a.clone(),
            dir: chart_dir(),
            values: json!({"replicas": replicas, "tag": t}),
        };
        book.add(
            "chart: StatefulSet values 2 to 1, whenScaled=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![chart(2)]),
                kubectl(&[
                    "-n",
                    &a,
                    "rollout",
                    "status",
                    "statefulset/db",
                    "--timeout=180s",
                ]),
            ],
            Op::Deploy(vec![chart(1)]),
            "(the data in it)",
        );
        linger(book, 15);
        let (t, a) = book.names();
        let chart = Decl::Chart {
            id: "db".into(),
            ns: a.clone(),
            dir: chart_dir(),
            values: json!({"replicas": 0, "tag": t}),
        };
        book.add(
            "remove a chart: its kept claim, bound, stays; its ConfigMap goes",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![chart]),
                Step::Bind(a.clone(), "kept".into()),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 10);
    }

    {
        let (t, a) = book.names();
        book.add(
            "remove a declared bare Pod with .destroy(): a Secret it owns, made by hand",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "runner",
                    Some(&a),
                    super::pod(&t, "runner", false),
                    Some(Pol::Destroy),
                )]),
                Step::Create(secret(
                    &t,
                    "pod-note",
                    &a,
                    vec![owner("v1", "Pod", "pods", &a, "runner", false)],
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 5);
    }

    for first in [false, true] {
        let (t, a) = book.names();
        let set = |scaled| {
            obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 2, "Retain", scaled),
                None,
            )
        };
        let scaler = obj(
            if first { "bound" } else { "scaler" },
            Some(&a),
            hpa(&t, "db", "StatefulSet", "db", 1),
            None,
        );
        let mut writes = vec![set("Delete"), scaler];
        if first {
            writes.reverse();
        }
        book.add(
            format!("turn on claim deletion and bound the set at one, autoscaler first = {first}"),
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![set("Retain")]),
            ],
            Op::Deploy(writes),
            "which the plan did not show",
        );
        book.all.last_mut().unwrap().bound = Some((2, first));
    }
    for deleted in ["Retain", "Delete"] {
        let (t, a) = book.names();
        let mut parallel = stateful_set(&t, "db", 2, deleted, "Retain");
        parallel["spec"]["podManagementPolicy"] = json!("Parallel");
        book.add(
            format!("replace retained StatefulSet to change podManagementPolicy, whenDeleted={deleted}"),
            vec![
                Step::Create(namespace(&t, &a)),
                deploy_one("db", &a, stateful_set(&t, "db", 2, deleted, "Retain")),
            ],
            write_one("db", &a, parallel),
            if deleted == "Retain" {
                "Kubernetes sets podManagementPolicy only when it creates a StatefulSet. Its whenDeleted policy keeps its claims. First put .destroy() on db and deploy without replacing it. Then make the change that replaces it"
            } else {
                "Kubernetes sets podManagementPolicy only when it creates a StatefulSet. Set whenDeleted to Retain in the deploy that adds .destroy(), or its claims and their data go with it. First put .destroy() on db and deploy without replacing it. Then make the change that replaces it"
            },
        );
        linger(book, 15);
    }

    for released in [false, true] {
        let (t, a) = book.names();
        let name = format!("{t}-disk");
        let mut disk = json!({"apiVersion":"v1","kind":"PersistentVolume",
            "metadata":meta(&t,&name,None,Value::Null),
            "spec":{"capacity":{"storage":"1Mi"},"accessModes":["ReadWriteOnce"],"storageClassName":"manual",
                "persistentVolumeReclaimPolicy":"Delete","hostPath":{"path":format!("/var/local/{t}")}}});
        let mut initial = disk.clone();
        disk["spec"]["claimRef"] = json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","namespace":a,
            "name":"gone","uid":"00000000-0000-0000-0000-000000000001"});
        if released {
            initial = disk.clone();
            initial["spec"]["persistentVolumeReclaimPolicy"] = json!("Retain");
        }
        let mut setup = vec![
            Step::Create(namespace(&t, &a)),
            Step::Deploy(vec![obj("disk", None, initial, Some(Pol::Destroy))]),
        ];
        if released {
            setup.push(kubectl(&[
                "wait",
                "--for=jsonpath={.status.phase}=Released",
                &format!("pv/{name}"),
                "--timeout=60s",
            ]));
        }
        book.add(
            if released {
                "switch a released volume from Retain to Delete"
            } else {
                "set a Delete volume's claimRef to a missing UID"
            },
            setup,
            Op::Deploy(vec![obj("disk", None, disk, Some(Pol::Destroy))]),
            if released {
                "the released volume's reclaim policy changes to Delete"
            } else {
                "is gone, so Kubernetes reclaims this volume under Delete"
            },
        );
    }
    for number in [203, 228] {
        book.next = number;
        let (t, a) = book.names();
        let set = |count, scaled| {
            obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", count, "Retain", scaled),
                None,
            )
        };
        let mut scaler = hpa(&t, "bound", "StatefulSet", "db", 1);
        scaler["metadata"]["namespace"] = json!(a);
        let mut setup = vec![
            Step::Create(namespace(&t, &a)),
            Step::Deploy(vec![set(2, "Retain")]),
            Step::Deploy(vec![set(1, "Retain")]),
            until(&["-n", &a, "wait", "--for=delete", "pod/db-1", "--timeout=5s"]),
        ];
        if number == 228 {
            setup.push(Step::Deploy(vec![set(1, "Delete")]));
        }
        setup.push(Step::Create(scaler));
        book.add(
            format!("raise replicas under an autoscaler with a retained claim, already deletes on scale-down = {}",number == 228),
            setup, Op::Deploy(vec![set(2,"Delete")]),
            "autoscaler bound scales StatefulSet db from 2 to 1 replicas",
        );
    }
    book.next = 215;
    for consent in [None, Some(Pol::Destroy)] {
        let (t, a) = book.names();
        let set = |scaled| {
            let mut value = stateful_set(&t, "db", 3, "Retain", scaled);
            value["spec"]["podManagementPolicy"] = json!("Parallel");
            value
        };
        let mut old = set("Retain");
        let mut scaler = hpa(&t, "bound", "StatefulSet", "db", 1);
        old["metadata"]["namespace"] = json!(a);
        scaler["metadata"]["namespace"] = json!(a);
        book.add(
            format!("create a set under an existing autoscaler with claims left by its predecessor, consent = {}",consent.is_some()),
            vec![
                Step::Create(namespace(&t,&a)),
                Step::Create(old),
                until(&["-n", &a,"wait","--for=jsonpath={.status.readyReplicas}=3","statefulset/db","--timeout=5s"]),
                kubectl(&["-n",&a,"delete","statefulset","db","--wait=true"]),
                until(&["-n", &a, "wait", "--for=delete", "pod/db-2", "--timeout=5s"]),
                Step::Create(scaler),
            ],
            Op::Deploy(vec![obj("db",Some(&a),set("Delete"),consent)]),
            if consent.is_some() {"go"} else {"this plan creates apps/StatefulSet/"},
        );
        linger(book, 30);
    }
    book.next = 222;
    replace_set(book, "Delete", "Delete");
    replace_set(book, "Delete", "Retain");
    book.next = 225;
    for source in ["Deployment", "StatefulSet", "ConfigMap"] {
        let (t, a) = book.names();
        let scale = source == "StatefulSet";
        let initial = match source {
            "Deployment" => deployment(&t, "parent", false, "x"),
            "StatefulSet" => stateful_set(&t, "db", 2, "Retain", "Delete"),
            _ => cm(&t, "parent", None, vec![]),
        };
        let parent = |value| obj("parent", Some(&a), value, Some(Pol::Destroy));
        let claim = if scale { "files-db-1" } else { "data" };
        let mut reader = deployment(&t, "reader", false, "z");
        let spec = &mut reader["spec"]["template"]["spec"];
        spec["volumes"] = json!([{"name":"data","persistentVolumeClaim":{"claimName":claim}}]);
        spec["containers"][0]["volumeMounts"] = json!([{"name":"data","mountPath":"/data"}]);
        let reader = obj("reader", Some(&a), reader, None);
        let mut setup = vec![
            Step::Create(namespace(&t, &a)),
            Step::Deploy(vec![parent(initial.clone())]),
        ];
        let mut next = vec![reader.clone()];
        if scale {
            next.push(parent(stateful_set(&t, "db", 1, "Retain", "Delete")));
        } else {
            let owns = if source == "Deployment" {
                json!({"apiVersion":"v1","kind":"Pod","name":format!("$first:pods:{a}:name"),"uid":format!("$first:pods:{a}:uid")})
            } else {
                owner("v1", "ConfigMap", "configmaps", &a, "parent", false)
            };
            setup.push(Step::Create(pvc(&t, claim, Some(&a), vec![owns])));
        }
        setup.push(Step::Deploy(vec![parent(initial), reader]));
        book.add(
            format!("{source} takes a bound claim mounted by a kept Deployment"),
            setup,
            Op::Deploy(next),
            "cannot be deleted while apps/Deployment/",
        );
    }
}

fn replace_set(book: &mut Book, initial: &str, policy: &str) {
    let (t, a) = book.names();
    let mut parallel = stateful_set(&t, "db", 2, policy, "Retain");
    parallel["spec"]["podManagementPolicy"] = json!("Parallel");
    book.add(
        format!("replace StatefulSet under .destroy() after whenDeleted {initial} to {policy}"),
        vec![
            Step::Create(namespace(&t, &a)),
            deploy_one("db", &a, stateful_set(&t, "db", 2, initial, "Retain")),
            kubectl(&[
                "-n",
                &a,
                "exec",
                "db-0",
                "--",
                "sh",
                "-c",
                "echo first > /files/value",
            ]),
            kubectl(&[
                "-n",
                &a,
                "exec",
                "db-1",
                "--",
                "sh",
                "-c",
                "echo second > /files/value",
            ]),
            Step::Deploy(vec![obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 2, policy, "Retain"),
                Some(Pol::Destroy),
            )]),
        ],
        Op::Deploy(vec![obj("db", Some(&a), parallel, Some(Pol::Destroy))]),
        "go",
    );
    book.all.last_mut().unwrap().check_files = Some(policy == "Retain");
    linger(book, 15);
}
