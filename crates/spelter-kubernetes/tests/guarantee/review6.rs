use serde_json::{Value, json};

use super::{
    ALPINE, Book, cm, cr, crd, dedicated, deployment, established, group, meta, namespace, obj,
    owner, pvc, secret, stateful_set,
};
use crate::{Decl, Op, Pol, Step};

const IDLE: &str = "trap 'exit 0' TERM; while :; do sleep 0.1; done";

fn kubectl(args: &[&str]) -> Step {
    Step::Kubectl(args.iter().map(|a| (*a).to_owned()).collect())
}

fn until(args: &[&str]) -> Step {
    Step::Until(args.iter().map(|a| (*a).to_owned()).collect())
}

fn linger(book: &mut Book, seconds: u64) {
    book.all.last_mut().unwrap().linger = seconds;
}

fn restricted(book: &mut Book, group: &str) {
    book.all.last_mut().unwrap().deployer = Some(group.to_owned());
}

fn revised(mut value: Value, revision: &str) -> Value {
    value["spec"]["template"]["metadata"]["annotations"] = json!({ "revision": revision });
    value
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
        let t = book.tag();
        let a = format!("{t}-a");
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
            Op::Deploy(vec![obj("web", Some(&a), web, None)]),
            "go",
        );
        linger(book, 20);
        let t = book.tag();
        let a = format!("{t}-a");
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
            Op::Deploy(vec![obj(
                "extra",
                Some(&a),
                replica_set(&t, "extra", None, 1, json!({"app":"extra"}), "1"),
                None,
            )]),
            "go",
        );
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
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
            Op::Deploy(vec![obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 1, "Retain", "Retain"),
                None,
            )]),
            "go",
        );
        linger(book, 15);
    }

    {
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
            Op::Deploy(vec![obj("run", Some(&a), ttl, None)]),
            "ttl 0",
        );
        linger(book, 10);
    }

    {
        let t = book.tag();
        let a = format!("{t}-a");
        let mut ttl = job(&t, "migrate", None, 1);
        ttl["spec"]["ttlSecondsAfterFinished"] = json!(0);
        book.add(
            "create a Job with ttlSecondsAfterFinished 0 (an ordinary migration Job)",
            vec![Step::Create(namespace(&t, &a))],
            Op::Deploy(vec![obj("migrate", Some(&a), ttl, None)]),
            "ttl 0",
        );
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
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
            Op::Deploy(vec![obj("run", Some(&a), ttl, None)]),
            "ttl 0",
        );
        linger(book, 20);
        let t = book.tag();
        let a = format!("{t}-a");
        let with = |seconds: u32| {
            let mut ttl = job(&t, "run", None, 1);
            ttl["spec"]["ttlSecondsAfterFinished"] = json!(seconds);
            ttl
        };
        book.add(
            "update: finished Job's ttlSecondsAfterFinished 3600 to 7200",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("run", Some(&a), with(3600), None)]),
                kubectl(&[
                    "-n",
                    &a,
                    "wait",
                    "--for=condition=complete",
                    "job/run",
                    "--timeout=120s",
                ]),
            ],
            Op::Deploy(vec![obj("run", Some(&a), with(7200), None)]),
            "ttl 7200",
        );
    }

    {
        let t = book.tag();
        let a = format!("{t}-a");
        let mut free = stateful_set(&t, "db", 3, "Retain", "Delete");
        free["spec"].as_object_mut().unwrap().remove("replicas");
        book.add(
            "update: StatefulSet of 3 drops replicas from the program, whenScaled=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 3, "Retain", "Delete"),
                    None,
                )]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), free, None)]),
            "(the data in it)",
        );
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "update: whenScaled Retain to Delete, claims of ordinals 1 and 2 left from an earlier scale-down",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 3, "Retain", "Retain"), None)]),
                Step::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 1, "Retain", "Retain"), None)]),
                until(&["-n", &a, "wait", "--for=delete", "pod/db-1", "pod/db-2", "--timeout=5s"]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), stateful_set(&t, "db", 1, "Retain", "Delete"), None)]),
            "go",
        );
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "update: whenScaled Retain to Delete and 2 to 1 in one write, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", "Retain"),
                    None,
                )]),
            ],
            Op::Deploy(vec![obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", 1, "Retain", "Delete"),
                None,
            )]),
            "(the data in it)",
        );
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "update: whenScaled Delete to Retain and 2 to 1 in one write, no word",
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
                stateful_set(&t, "db", 1, "Retain", "Retain"),
                None,
            )]),
            "go",
        );
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
        let mut parallel = stateful_set(&t, "db", 2, "Retain", "Retain");
        parallel["spec"]["podManagementPolicy"] = json!("Parallel");
        book.add(
            "replace: StatefulSet podManagementPolicy to Parallel, whenDeleted=Retain, .destroy() on the set",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, "Retain", "Retain"),
                    None,
                )]),
                kubectl(&["-n",&a,"exec","db-0","--","sh","-c","echo first > /files/value"]),
                kubectl(&["-n",&a,"exec","db-1","--","sh","-c","echo second > /files/value"]),
                Step::Deploy(vec![obj("db",Some(&a),stateful_set(&t,"db",2,"Retain","Retain"),Some(Pol::Destroy))]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), parallel, Some(Pol::Destroy))]),
            "go",
        );
        book.all.last_mut().unwrap().check_files = true;
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
        let mut bigger = stateful_set(&t, "db", 1, "Delete", "Retain");
        bigger["spec"]["volumeClaimTemplates"][0]["spec"]["resources"]["requests"]["storage"] =
            json!("2Mi");
        book.add(
            "update: StatefulSet claim template 1Mi to 2Mi, whenDeleted=Delete, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 1, "Delete", "Retain"),
                    None,
                )]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), bigger, None)]),
            "cannot change volumeClaimTemplates in place",
        );
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "update a Deployment's template: a bound claim owned by its pod, Delete reclaim, no word",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("web", Some(&a), deployment(&t, "web", false, "x"), None)]),
                kubectl(&["-n", &a, "rollout", "status", "deployment/web", "--timeout=120s"]),
                Step::OwnedByFirst(a.clone(), "pods".into(), "v1".into(), "Pod".into(),
                    pvc(&t, "cache", Some(&a), vec![])),
                Step::Bind(a.clone(), "cache".into()),
            ],
            Op::Deploy(vec![obj("web", Some(&a), revised(deployment(&t, "web", false, "x"), "2"), None)]),
            "go",
        );
        linger(book, 15);
        let t = book.tag();
        let a = format!("{t}-a");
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
            Op::Deploy(vec![obj("run", Some(&a), suspended, None)]),
            "go",
        );
        linger(book, 15);
    }

    {
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
        let v1 = json!({"apiVersion":"autoscaling/v1","kind":"HorizontalPodAutoscaler",
            "metadata": meta(&t, "db", None, Value::Null),
            "spec":{"scaleTargetRef":{"apiVersion":"apps/v1","kind":"StatefulSet","name":"db"},
                "minReplicas":1,"maxReplicas":1,"targetCPUUtilizationPercentage":50}});
        book.add(
            "create autoscaling/v1 HPA of most 1 on a StatefulSet of 2, whenScaled=Delete, no word",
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
                obj("scaler", Some(&a), v1, None),
            ]),
            "(the data in it)",
        );
        linger(book, 45);
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "create HPA of most 2 on a StatefulSet of 2, whenScaled=Delete, no word",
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
                obj(
                    "scaler",
                    Some(&a),
                    hpa(&t, "db", "StatefulSet", "db", 2),
                    None,
                ),
            ]),
            "go",
        );
        linger(book, 30);
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "create two HPAs on a StatefulSet of 2, most 2 with .destroy() and most 1 without",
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
                obj(
                    "wide",
                    Some(&a),
                    hpa(&t, "wide", "StatefulSet", "db", 2),
                    Some(Pol::Destroy),
                ),
                obj(
                    "narrow",
                    Some(&a),
                    hpa(&t, "narrow", "StatefulSet", "db", 1),
                    None,
                ),
            ]),
            "(the data in it)",
        );
        linger(book, 45);
    }

    {
        let t = book.tag();
        let a = format!("{t}-a");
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
                Step::Deploy(vec![obj("page", Some(&a), cm(&t, "page", None, vec![]), None)]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        let t = book.tag();
        let a = format!("{t}-a");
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
                Step::Deploy(vec![obj(
                    "parent",
                    Some(&a),
                    cm(&t, "parent", None, vec![]),
                    None,
                )]),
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
            let t = book.tag();
            let a = format!("{t}-a");
            book.add(
                format!("namespace no word: cluster-scoped custom resource of a kind defined {age}s before, owned by the namespace"),
                vec![
                    Step::Deploy(vec![
                        dedicated(&a, None),
                        obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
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
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "restricted deployer that may not read definitions: namespace no word, cluster-scoped custom resource of a kind defined just before, owned by the namespace",
            vec![
                Step::Create(crd(&t, "Tenant", "tenants", "Cluster")),
                established(&t, "tenants"),
                Step::Deploy(vec![
                    dedicated(&a, None),
                    obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
                ]),
                Step::Create(cr(&t, "Tenant", &format!("{t}-acme"), None,
                    vec![owner("v1", "Namespace", "namespaces", "-", &a, false)])),
            ],
            Op::Destroy,
            "go",
        );
        restricted(book, "apiextensions.k8s.io");
        linger(book, 70);
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "restricted deployer that may not list pods removes a Deployment",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "web",
                    Some(&a),
                    deployment(&t, "web", false, "x"),
                    None,
                )]),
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "two stages: remove this stage's ConfigMap, owning the other stage's declared ConfigMap",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj("parent", Some(&a), cm(&t, "parent", None, vec![]), Some(Pol::Destroy))]),
                Step::DeployStage("other".into(), vec![obj("theirs", Some(&a), cm(&t, "theirs", None, vec![]), None)]),
                Step::Patch("cm".into(), a.clone(), "theirs".into(), json!({"metadata":{"ownerReferences":[
                    owner("v1", "ConfigMap", "configmaps", &a, "parent", false)]}})),
            ],
            Op::Deploy(vec![]),
            "held by stack",
        );
        linger(book, 5);
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved removal of ConfigMap: its Secret is deleted and made again, not owned, before apply",
            parent_and(&t, &a),
            Op::Saved(vec![], vec![
                kubectl(&["-n", &a, "delete", "secret", "note"]),
                Step::Create(secret(&t, "note", &a, vec![])),
            ]),
            "which the review showed going with it",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        let mut setup = parent_and(&t, &a);
        setup.insert(
            1,
            Step::Deploy(vec![
                obj("parent", Some(&a), cm(&t, "parent", None, vec![]), None),
                obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None),
            ]),
        );
        setup.remove(2);
        book.add(
            "saved removal of ConfigMap: its Secret gains a second owner the plan keeps before apply",
            setup,
            Op::Saved(vec![obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None)], vec![
                Step::Patch("secret".into(), a.clone(), "note".into(), json!({"metadata":{"ownerReferences":[
                    owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
                    owner("v1", "ConfigMap", "configmaps", &a, "keep", false)]}})),
            ]),
            "which the review showed going with it",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved removal of ConfigMap: a Secret it shares with a kept ConfigMap loses the kept owner before apply",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![
                    obj("parent", Some(&a), cm(&t, "parent", None, vec![]), None),
                    obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None),
                ]),
                Step::Create(secret(&t, "note", &a, vec![
                    owner("v1", "ConfigMap", "configmaps", &a, "parent", false),
                    owner("v1", "ConfigMap", "configmaps", &a, "keep", false)])),
            ],
            Op::Saved(vec![obj("keep", Some(&a), cm(&t, "keep", None, vec![]), None)], vec![
                Step::Patch("secret".into(), a.clone(), "note".into(), json!({"metadata":{"ownerReferences":[
                    owner("v1", "ConfigMap", "configmaps", &a, "parent", false)]}})),
            ]),
            "which the review did not show",
        );
        let t = book.tag();
        let a = format!("{t}-a");
        book.add(
            "saved destroy of namespace .destroy(): a ConfigMap appears before apply",
            vec![Step::Deploy(vec![
                dedicated(&a, Some(Pol::Destroy)),
                obj("page", Some(&a), cm(&t, "page", None, vec![]), None),
            ])],
            Op::SavedDestroy(vec![Step::Create(cm(&t, "late", Some(&a), vec![]))]),
            "which the review did not show",
        );
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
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
        let t = book.tag();
        let a = format!("{t}-a");
        let mut parallel = stateful_set(&t, "db", 2, deleted, "Retain");
        parallel["spec"]["podManagementPolicy"] = json!("Parallel");
        book.add(
            format!("replace retained StatefulSet to change podManagementPolicy, whenDeleted={deleted}"),
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![obj(
                    "db",
                    Some(&a),
                    stateful_set(&t, "db", 2, deleted, "Retain"),
                    None,
                )]),
            ],
            Op::Deploy(vec![obj("db", Some(&a), parallel, None)]),
            if deleted == "Retain" {
                "Kubernetes sets podManagementPolicy only when it creates a StatefulSet. Its whenDeleted policy keeps its claims. First put .destroy() on db and deploy that change alone. Then make the change that replaces it"
            } else {
                "Kubernetes sets podManagementPolicy only when it creates a StatefulSet. Its whenDeleted policy deletes its claims and any volumes reclaimed with them. First put .destroy() on db and deploy that change alone. Then make the change that replaces it"
            },
        );
        linger(book, 15);
    }

    for released in [false, true] {
        let t = book.tag();
        let a = format!("{t}-a");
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
    {
        let t = book.tag();
        let a = format!("{t}-a");
        let set = |count, scaled| {
            obj(
                "db",
                Some(&a),
                stateful_set(&t, "db", count, "Retain", scaled),
                None,
            )
        };
        let scaler = || {
            obj(
                "bound",
                Some(&a),
                hpa(&t, "bound", "StatefulSet", "db", 1),
                None,
            )
        };
        book.add(
            "scale back up under an existing autoscaler after a scale-down kept a bound claim",
            vec![
                Step::Create(namespace(&t, &a)),
                Step::Deploy(vec![set(2, "Retain")]),
                Step::Deploy(vec![set(1, "Retain"), scaler()]),
                until(&["-n", &a, "wait", "--for=delete", "pod/db-1", "--timeout=5s"]),
            ],
            Op::Deploy(vec![set(2, "Delete"), scaler()]),
            "autoscaler bound scales StatefulSet db from 2 to 1 replicas",
        );
    }
}
