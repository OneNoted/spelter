use serde_json::{Value, json};

use super::{
    ALPINE, Book, cm, cr, crd, database, declared_map, dedicated, deploy_one, deployment,
    established, first_owner, group, hpa, kubectl, linger, map_owner, meta, namespace,
    namespace_owner, obj, owner, pvc, restricted, revised, role_owner, secret, stateful_set,
    widget_owner, widgets, write_one,
};
use crate::{Decl, Op, Pol, Step};

fn until(command: &str) -> Step {
    Step::Until(super::args(command))
}

fn job(tag: &str, name: &str, ns: Option<&str>, seconds: u32) -> Value {
    json!({"apiVersion":"batch/v1","kind":"Job","metadata": meta(tag, name, ns, Value::Null),
        "spec":{"backoffLimit":0,"template":{"spec":{"restartPolicy":"Never","terminationGracePeriodSeconds":0,
            "containers":[{"name":"c","image":ALPINE,"command":["sleep",seconds.to_string()]}]}}}})
}

fn chart_dir() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/guarantee/chart-db")
        .display()
        .to_string()
}

pub(super) fn more(book: &mut Book) {
    book.next = 162;
    {
        let (t, a) = book.names();
        let mut ttl = job(&t, "migrate", None, 1);
        ttl["spec"]["ttlSecondsAfterFinished"] = json!(0);
        book.in_namespace(
            "create a Job with ttlSecondsAfterFinished 0 (an ordinary migration Job)",
            vec![],
            write_one("migrate", &a, ttl),
            "ttl 0",
        );
        linger(book, 15);
        book.next = 164;
        let (t, a) = book.names();
        let with = |seconds: u32| {
            let mut ttl = job(&t, "run", None, 1);
            ttl["spec"]["ttlSecondsAfterFinished"] = json!(seconds);
            ttl
        };
        book.in_namespace(
            "update: finished Job's ttlSecondsAfterFinished 3600 to 7200",
            vec![
                deploy_one("run", &a, with(3600)),
                kubectl(&format!(
                    "-n {a} wait --for=condition=complete job/run --timeout=120s"
                )),
            ],
            write_one("run", &a, with(7200)),
            "ttl 7200",
        );
    }

    {
        let (t, a) = book.names();
        let mut free = stateful_set(&t, "db", 3, "Retain", "Delete");
        free["spec"].as_object_mut().unwrap().remove("replicas");
        book.in_namespace(
            "update: StatefulSet of 3 drops replicas from the program, whenScaled=Delete, no word",
            vec![deploy_one(
                "db",
                &a,
                stateful_set(&t, "db", 3, "Retain", "Delete"),
            )],
            write_one("db", &a, free),
            "(the data in it)",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.in_namespace(
            "update: whenScaled Retain to Delete, claims of ordinals 1 and 2 left from an earlier scale-down",
            vec![
                deploy_one("db", &a, stateful_set(&t, "db", 3, "Retain", "Retain")),
                deploy_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Retain")),
                until(&format!("-n {a} wait --for=delete pod/db-1 pod/db-2 --timeout=5s")),
            ],
            write_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Delete")),
            "go",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.in_namespace(
            "update: whenScaled Retain to Delete and 2 to 1 in one write, no word",
            vec![deploy_one(
                "db",
                &a,
                stateful_set(&t, "db", 2, "Retain", "Retain"),
            )],
            write_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Delete")),
            "(the data in it)",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.in_namespace(
            "update: whenScaled Delete to Retain and 2 to 1 in one write, no word",
            vec![deploy_one(
                "db",
                &a,
                stateful_set(&t, "db", 2, "Retain", "Delete"),
            )],
            write_one("db", &a, stateful_set(&t, "db", 1, "Retain", "Retain")),
            "go",
        );
        linger(book, 15);
        replace_set(book, "Retain", "Retain");
        let (t, a) = book.names();
        let mut bigger = stateful_set(&t, "db", 1, "Delete", "Retain");
        bigger["spec"]["volumeClaimTemplates"][0]["spec"]["resources"]["requests"]["storage"] =
            json!("2Mi");
        book.in_namespace(
            "update: StatefulSet claim template 1Mi to 2Mi, whenDeleted=Delete, no word",
            vec![deploy_one(
                "db",
                &a,
                stateful_set(&t, "db", 1, "Delete", "Retain"),
            )],
            write_one("db", &a, bigger),
            "cannot change volumeClaimTemplates in place",
        );
        linger(book, 15);
        let (t, a) = book.names();
        book.in_namespace(
            "update a Deployment's template: a bound claim owned by its pod, Delete reclaim, no word",
            vec![
                deploy_one("web", &a, deployment(&t, "web", false, "x")),
                kubectl(&format!("-n {a} rollout status deployment/web --timeout=120s")),
                Step::Create(pvc(&t, "cache", Some(&a), vec![first_owner(&a, "pods", "v1", "Pod")])),
                Step::Bind(a.clone(), "cache".into()),
            ],
            write_one("web", &a, revised(deployment(&t, "web", false, "x"), "2")),
            "go",
        );
        linger(book, 15);
        book.next = 173;
    }

    {
        let (t, a) = book.names();
        let mut set = stateful_set(&t, "db", 3, "Retain", "Delete");
        set["spec"]["podManagementPolicy"] = json!("Parallel");
        book.in_namespace(
            "create a StatefulSet of 3 (Parallel, whenScaled=Delete) and an HPA of most 1 in one deploy, no word",
            vec![],
            Op::Deploy(vec![
                obj("db", Some(&a), set, None),
                obj("scaler", Some(&a), hpa(&t, "db", "StatefulSet", "db", 1), None),
            ]),
            "which the plan did not show",
        );
        book.all.last_mut().unwrap().bound = Some((3, false));
        let (t, a) = book.names();
        book.in_namespace(
            "update HPA scaleTargetRef from a Deployment to a StatefulSet of 2, most 1, whenScaled=Delete, no word",
            vec![
                Step::Deploy(vec![
                    obj("web", Some(&a), deployment(&t, "web", false, "x"), None),
                    database(&t,&a,2,"Retain","Delete",None),
                    obj("scaler", Some(&a), hpa(&t, "scaler", "Deployment", "web", 1), None),
                ]),
            ],
            Op::Deploy(vec![
                obj("web", Some(&a), deployment(&t, "web", false, "x"), None),
                database(&t,&a,2,"Retain","Delete",None),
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
            let db = database(&t, &a, 2, "Retain", "Delete", None);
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
            book.in_namespace(
                name,
                vec![Step::Deploy(vec![db])],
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
        book.in_namespace(
            "remove ConfigMap: in its namespace, Widgets of a definition naming a conversion webhook that is down",
            vec![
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
        book.in_namespace(
            "remove ConfigMap: a Widget it owns, of a definition serving v1 and v2",
            vec![
                Step::Create(two),
                established(&t, "widgets"),
                Step::Deploy(vec![declared_map(&t, &a, "parent")]),
                Step::Create(cr(
                    &t,
                    "Widget",
                    "w",
                    Some(&a),
                    vec![map_owner(&a, "parent")],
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
                        vec![namespace_owner(&a)])),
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
                    vec![namespace_owner(&a)])),
            ],
            Op::Destroy,
            "go",
        );
        restricted(book, "apiextensions.k8s.io");
        linger(book, 70);
        let (t, a) = book.names();
        book.in_namespace(
            "restricted deployer that may not list pods removes a Deployment",
            vec![
                deploy_one("web", &a, deployment(&t, "web", false, "x")),
                kubectl(&format!(
                    "-n {a} rollout status deployment/web --timeout=120s"
                )),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        restricted(book, "=pods");
        linger(book, 15);
        let (t, a) = book.names();
        book.in_namespace(
            "remove a young declared CRD with .destroy(): its custom resource owns a Secret",
            vec![
                Step::Deploy(vec![widgets(&t)]),
                established(&t, "widgets"),
                Step::Create(cr(&t, "Widget", "w", Some(&a), vec![])),
                secret(&t, "note", &a, vec![widget_owner(&t, &a, false)]),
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
        let by_role = || role_owner(&reader, true);
        book.in_namespace(
            "remove ClusterRole: Secrets in two namespaces it controls, blockOwnerDeletion",
            vec![
                Step::Create(namespace(&t, &b)),
                Step::Deploy(vec![obj("reader", None, role, None)]),
                secret(&t, "one", &a, vec![by_role()]),
                secret(&t, "two", &b, vec![by_role()]),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 10);
    }

    {
        let (t, a) = book.names();
        book.in_namespace(
            "two stages: remove this stage's ConfigMap, owning the other stage's declared ConfigMap",
            vec![
                Step::Deploy(vec![obj("parent", Some(&a), cm(&t, "parent", None, vec![]), Some(Pol::Destroy))]),
                Step::DeployStage("other".into(), vec![declared_map(&t, &a, "theirs")]),
                Step::Patch("cm".into(), a.clone(), "theirs".into(), json!({"metadata":{"ownerReferences":[
                    map_owner(&a, "parent")]}})),
            ],
            Op::Deploy(vec![]),
            "held by stack",
        );
        linger(book, 5);
        let (t, a) = book.names();
        book.in_namespace(
            "two stacks: A's StatefulSet scale-down 2 to 1 with .destroy() takes stack B's declared claim files-db-1",
            vec![
                Step::DeployAs(format!("{t}b"), vec![obj("claim", Some(&a), pvc(&t, "files-db-1", None, vec![]), None)]),
                Step::Deploy(vec![database(&t,&a,2,"Retain","Delete",Some(Pol::Destroy))]),
                kubectl(&format!("-n {a} rollout status statefulset/db --timeout=180s")),
            ],
            Op::Deploy(vec![database(&t,&a,1,"Retain","Delete",Some(Pol::Destroy))]),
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
                secret(
                    t,
                    "note",
                    a,
                    vec![owner("v1", "ConfigMap", "configmaps", a, "parent", false)],
                ),
            ]
        };
        let (t, a) = book.names();
        book.add(
            "saved removal of ConfigMap: its Secret is deleted and made again, still owned by it, before apply",
            parent_and(&t, &a),
            Op::Saved(vec![], vec![
                kubectl(&format!("-n {a} delete secret note")),
                secret(&t, "note", &a,
                    vec![map_owner(&a, "parent")]),
            ]),
            "go",
        );
        let (t, a) = book.names();
        book.add(
            "saved removal of ConfigMap: its Secret is deleted and made again, not owned, before apply",
            parent_and(&t, &a),
            Op::Saved(vec![], vec![
                kubectl(&format!("-n {a} delete secret note")),
                secret(&t, "note", &a, vec![]),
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
                    map_owner(&a, "parent"),
                    map_owner(&a, "keep")]}})),
            ]),
            "which the review showed going with it",
        );
        let (t, a) = book.names();
        book.in_namespace(
            "saved removal of ConfigMap: a Secret it shares with a kept ConfigMap loses the kept owner before apply",
            vec![
                Step::Deploy(vec![
                    declared_map(&t, &a, "parent"),
                    declared_map(&t, &a, "keep"),
                ]),
                secret(&t, "note", &a, vec![
                    map_owner(&a, "parent"),
                    map_owner(&a, "keep")]),
            ],
            Op::Saved(vec![declared_map(&t, &a, "keep")], vec![
                Step::Patch("secret".into(), a.clone(), "note".into(), json!({"metadata":{"ownerReferences":[
                    map_owner(&a, "parent")]}})),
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
        book.in_namespace(
            "saved scale-down 2 to 1 with .destroy(): the claim it takes is being deleted before apply",
            vec![
                Step::Deploy(vec![database(&t,&a,2,"Retain","Delete",Some(Pol::Destroy))]),
                kubectl(&format!("-n {a} rollout status statefulset/db --timeout=180s")),
            ],
            Op::Saved(
                vec![database(&t,&a,1,"Retain","Delete",Some(Pol::Destroy))],
                vec![kubectl(&format!("-n {a} delete pvc files-db-1 --wait=false"))],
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
        book.in_namespace(
            "chart: StatefulSet values 2 to 1, whenScaled=Delete, no word",
            vec![
                Step::Deploy(vec![chart(2)]),
                kubectl(&format!(
                    "-n {a} rollout status statefulset/db --timeout=180s"
                )),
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
        book.in_namespace(
            "remove a chart: its kept claim, bound, stays; its ConfigMap goes",
            vec![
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
        book.in_namespace(
            "remove a declared bare Pod with .destroy(): a Secret it owns, made by hand",
            vec![
                Step::Deploy(vec![obj(
                    "runner",
                    Some(&a),
                    super::pod(&t, "runner", false),
                    Some(Pol::Destroy),
                )]),
                secret(
                    &t,
                    "pod-note",
                    &a,
                    vec![owner("v1", "Pod", "pods", &a, "runner", false)],
                ),
            ],
            Op::Deploy(vec![]),
            "go",
        );
        linger(book, 5);
    }

    for first in [false, true] {
        let (t, a) = book.names();
        let set = |scaled| database(&t, &a, 2, "Retain", scaled, None);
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
        book.in_namespace(
            format!("turn on claim deletion and bound the set at one, autoscaler first = {first}"),
            vec![Step::Deploy(vec![set("Retain")])],
            Op::Deploy(writes),
            "which the plan did not show",
        );
        book.all.last_mut().unwrap().bound = Some((2, first));
    }
    for deleted in ["Retain", "Delete"] {
        let (t, a) = book.names();
        let mut parallel = stateful_set(&t, "db", 2, deleted, "Retain");
        parallel["spec"]["podManagementPolicy"] = json!("Parallel");
        book.in_namespace(
            format!("replace retained StatefulSet to change podManagementPolicy, whenDeleted={deleted}"),
            vec![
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

    for number in [201, 202, 235, 236] {
        book.next = number;
        let released = matches!(number, 202 | 235);
        let (t, a) = book.names();
        let name = format!("{t}-disk");
        let mut disk = json!({"apiVersion":"v1","kind":"PersistentVolume",
            "metadata":meta(&t,&name,None,Value::Null),
            "spec":{"capacity":{"storage":"1Mi"},"accessModes":["ReadWriteOnce"],"storageClassName":"manual",
                "persistentVolumeReclaimPolicy":"Delete","hostPath":{"path":format!("/var/local/{t}")}}});
        let mut initial = disk.clone();
        disk["spec"]["claimRef"] = json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","namespace":a,
            "name":"gone","uid":"00000000-0000-0000-0000-000000000001"});
        if number == 236 {
            book.in_namespace(
                "create a Delete volume with a missing claim UID",
                vec![],
                Op::Deploy(vec![obj("disk", None, disk, Some(Pol::Destroy))]),
                "under Delete can delete the volume and its data",
            );
            continue;
        }
        if released {
            initial = disk.clone();
            initial["spec"]["persistentVolumeReclaimPolicy"] = json!("Retain");
        }
        let mut setup = vec![
            Step::Create(namespace(&t, &a)),
            Step::Deploy(vec![obj("disk", None, initial, Some(Pol::Destroy))]),
        ];
        if released {
            setup.push(kubectl(&format!(
                "wait --for=jsonpath={{.status.phase}}=Released pv/{name} --timeout=60s"
            )));
        }
        if number == 235 {
            disk["spec"].as_object_mut().unwrap().remove("claimRef");
        }
        book.add(
            if number == 235 {
                "clear a claim UID while switching to Delete"
            } else if released {
                "switch a released volume from Retain to Delete"
            } else {
                "set a Delete volume's claimRef to a missing UID"
            },
            setup,
            Op::Deploy(vec![obj("disk", None, disk, Some(Pol::Destroy))]),
            if number == 202 {
                "the released volume's reclaim policy changes to Delete"
            } else {
                "under Delete can delete the volume and its data"
            },
        );
    }
    for (number, enabled) in [(203, false), (228, true)] {
        book.next = number;
        let (t, a) = book.names();
        let set = |count, scaled| database(&t, &a, count, "Retain", scaled, None);
        let mut scaler = hpa(&t, "bound", "StatefulSet", "db", 1);
        let mut smaller = vec![set(1, "Retain")];
        let mut larger = vec![set(2, "Delete")];
        if !enabled {
            let bound = obj("bound", Some(&a), scaler.clone(), None);
            smaller.push(bound.clone());
            larger.push(bound);
        }
        let mut setup = vec![
            Step::Deploy(vec![set(2, "Retain")]),
            Step::Deploy(smaller),
            until(&format!("-n {a} wait --for=delete pod/db-1 --timeout=5s")),
        ];
        if enabled {
            setup.push(Step::Deploy(vec![set(1, "Delete")]));
            scaler["metadata"]["namespace"] = json!(a);
            setup.push(Step::Create(scaler));
        }
        book.in_namespace(
            format!("raise replicas under an autoscaler with a retained claim, already deletes on scale-down = {enabled}"),
            setup,
            Op::Deploy(larger),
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
                until(&format!("-n {a} wait --for=jsonpath={{.status.readyReplicas}}=3 statefulset/db --timeout=5s")),
                kubectl(&format!("-n {a} delete statefulset db --wait=true")),
                until(&format!("-n {a} wait --for=delete pod/db-2 --timeout=5s")),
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
    for source in ["Deployment", "StatefulSet", "ConfigMap", "new reader"] {
        if source == "new reader" {
            book.next = 229;
        }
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
                first_owner(&a, "pods", "v1", "Pod")
            } else {
                map_owner(&a, "parent")
            };
            setup.push(Step::Create(pvc(&t, claim, Some(&a), vec![owns])));
        }
        if source == "new reader" {
            setup.push(Step::Bind(a.clone(), claim.into()));
        } else {
            setup.push(Step::Deploy(vec![parent(initial), reader]));
        }
        book.add(
            format!("remove or scale a parent of a claim mounted by a kept Deployment ({source})"),
            setup,
            Op::Deploy(next),
            if scale {
                "files-db-1 cannot be deleted while apps/Deployment/"
            } else {
                "data cannot be deleted while apps/Deployment/"
            },
        );
    }
    let reader = |tag: &str, ns: &str| {
        let mut pod = super::pod(tag, "reader", false);
        pod["metadata"]["namespace"] = json!(ns);
        pod["spec"]["volumes"] =
            json!([{"name":"data","persistentVolumeClaim":{"claimName":"data"}}]);
        pod["spec"]["containers"] = json!([super::container(&["data"])]);
        pod
    };
    let ready = |ns: &str| {
        kubectl(&format!(
            "-n {ns} wait --for=condition=Ready pod/reader --timeout=120s"
        ))
    };
    book.next = 230;
    let (t, a) = book.names();
    book.in_namespace(
        "remove a mounted claim without permission to list Pods",
        vec![
            Step::Deploy(vec![obj(
                "data",
                Some(&a),
                pvc(&t, "data", None, vec![]),
                Some(Pol::Destroy),
            )]),
            Step::Create(reader(&t, &a)),
            ready(&a),
        ],
        Op::Deploy(vec![]),
        "cannot list Pods",
    );
    restricted(book, "=pods");
    book.next = 233;
    let (t, a) = book.names();
    let mut reader = reader(&t, &a);
    reader["metadata"]["ownerReferences"] = json!([
        owner("v1", "ConfigMap", "configmaps", &a, "gone", true),
        map_owner(&a, "stay")
    ]);
    book.in_namespace(
        "a kept second owner keeps the Pod mounting a claim",
        vec![
            Step::Deploy(vec![obj(
                "gone",
                Some(&a),
                cm(&t, "gone", None, vec![]),
                Some(Pol::Destroy),
            )]),
            Step::Create(cm(&t, "stay", Some(&a), vec![])),
            Step::Create(pvc(&t, "data", Some(&a), vec![map_owner(&a, "gone")])),
            Step::Create(reader),
            ready(&a),
        ],
        Op::Deploy(vec![]),
        "data cannot be deleted while core/ConfigMap/",
    );
    book.next = 231;
    let generated = |ns: &str| Decl::Generated {
        name: "creds".into(),
        ns: ns.into(),
    };
    let (t, a) = book.names();
    book.add(
        "destroy a namespace holding another stack's generated Secret",
        vec![
            Step::Deploy(vec![dedicated(&a, Some(Pol::Destroy))]),
            Step::DeployAs(format!("{t}b"), vec![generated(&a)]),
        ],
        Op::Destroy,
        "held by stack",
    );
    let (t, a) = book.names();
    book.in_namespace(
        "a generated Secret's child disappears before saved removal",
        vec![
            Step::Deploy(vec![generated(&a)]),
            secret(
                &t,
                "child",
                &a,
                vec![owner("v1", "Secret", "secrets", &a, "creds", false)],
            ),
        ],
        Op::Saved(
            vec![],
            vec![kubectl(&format!("-n {a} delete secret child"))],
        ),
        "go",
    );
}

fn replace_set(book: &mut Book, initial: &str, policy: &str) {
    let (t, a) = book.names();
    let mut parallel = stateful_set(&t, "db", 2, policy, "Retain");
    parallel["spec"]["podManagementPolicy"] = json!("Parallel");
    let write = |pod: &str, value: &str| {
        let mut args = super::args(&format!("-n {a} exec {pod} -- sh -c"));
        args.push(format!("echo {value} > /files/value"));
        Step::Kubectl(args)
    };
    book.in_namespace(
        format!("replace StatefulSet under .destroy() after whenDeleted {initial} to {policy}"),
        vec![
            deploy_one("db", &a, stateful_set(&t, "db", 2, initial, "Retain")),
            write("db-0", "first"),
            write("db-1", "second"),
            Step::Deploy(vec![database(
                &t,
                &a,
                2,
                policy,
                "Retain",
                Some(Pol::Destroy),
            )]),
        ],
        Op::Deploy(vec![obj("db", Some(&a), parallel, Some(Pol::Destroy))]),
        "go",
    );
    book.all.last_mut().unwrap().check_files = Some(policy == "Retain");
    linger(book, 15);
}
