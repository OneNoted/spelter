//! What a plan shows is exactly what the deploy deletes, against a real
//! cluster: the cases a review proved by running, each named or refused
//! as the four tiers say, and what reading a namespace costs.

use super::*;
use serde_json::Value;
use spelter::{RemovalPolicy, ResourceExt};
use spelter_kubernetes::{Manifest, Object};

/// Create an object from JSON, as a person would with kubectl.
fn create(value: &Value) {
    let file = tempfile::NamedTempFile::new().unwrap();
    serde_json::to_writer(&file, value).unwrap();
    kubectl(&["create", "-f", file.path().to_str().unwrap()]);
}

/// An owner reference to the object `kind/name` in `ns`, as a person
/// writes it by hand.
fn owned_by(ns: &str, api_version: &str, kind: &str, name: &str) -> Value {
    let plural = kind.to_lowercase();
    json!([{"apiVersion": api_version, "kind": kind, "name": name,
        "uid": uid(ns, &format!("{plural}/{name}"))}])
}

/// The owner reference of a cluster-scoped object.
fn owned_by_cluster(api_version: &str, kind: &str, resource: &str, name: &str) -> Value {
    let uid = kubectl(&["get", resource, name, "-o", "jsonpath={.metadata.uid}"]);
    json!([{"apiVersion": api_version, "kind": kind, "name": name, "uid": uid}])
}

/// A Deployment that idles, with a generic ephemeral volume whose claim
/// template says only what a person would: no metadata, no volume mode.
fn with_scratch(selector: &str) -> Value {
    let labels = json!({"app": "web", "tier": selector});
    json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"web"},
        "spec":{"replicas":1,"selector":{"matchLabels":labels},
            "template":{"metadata":{"labels":labels},"spec":{"terminationGracePeriodSeconds":1,
                "containers":[{"name":"web","image":ALPINE,"command":["sh","-c",IDLE],
                    "volumeMounts":[{"name":"scratch","mountPath":"/scratch"}]}],
                "volumes":[{"name":"scratch","ephemeral":{"volumeClaimTemplate":{"spec":{
                    "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}}}]}}}})
}

/// The names of the claims in a namespace.
fn claims(ns: &str) -> Vec<String> {
    kubectl(&[
        "-n",
        ns,
        "get",
        "pvc",
        "-o",
        "jsonpath={.items[*].metadata.name}",
    ])
    .split_whitespace()
    .map(str::to_owned)
    .collect()
}

/// Finding 1. A Secret made by hand that names a declared ConfigMap as
/// its owner goes with that ConfigMap: the plan names it, and nothing it
/// does not name goes.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_names_a_declared_object_as_owner_is_named_with_it() -> Result<()> {
    let ns = format!("owner-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |with: bool| {
        let name = ns.clone();
        Stack::new("owner")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    if with {
                        Namespace::existing(&cx, name).config_map("parent", [("a", "b")])?;
                    }
                    Ok(())
                }
            })
    };
    app(true).deploy(&options).await?;
    create(&json!({"apiVersion":"v1","kind":"Secret",
        "metadata":{"name":"precious","namespace":ns,
            "ownerReferences":owned_by(&ns, "v1", "ConfigMap", "parent")},
        "stringData":{"password":"only-copy"}}));
    let shown = app(false).plan(&options).await?.render(false);
    assert_eq!(
        shown.trim_end(),
        format!(
            "Plan: 1 to delete\n\n- parent (Kubernetes.Object)\n    destination {}\n    target \"core/ConfigMap/{ns}/parent\"\n    this also deletes core/Secret/{ns}/precious, not declared by this stack",
            shown
                .lines()
                .find_map(|line| line.strip_prefix("    destination "))
                .unwrap_or_default()
        ),
        "{shown}"
    );
    app(false).deploy(&options).await?;
    wait_for("the owned Secret to go", || {
        !present(&ns, "secret/precious")
    });
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Findings 1 and 3. Destroying a stage whose dedicated namespace holds
/// what someone made by hand, or what a cluster puts in every namespace,
/// names each once, under what takes it most directly, and goes: a Secret
/// a declared ConfigMap owns, a loose Secret, a long-lived token, and a
/// mesh's certificate, a network policy, a quota, limits and a role
/// binding. What Kubernetes makes by itself is not named.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_someone_put_in_a_namespace_is_named_once_and_goes_with_it() -> Result<()> {
    let ns = format!("injected-{}", std::process::id());
    let state = MemoryState::new();
    let options = Options::stage("test");
    let name = ns.clone();
    let app = Stack::new("injected")
        .provide(Kubernetes::context(context()))
        .state(state.clone())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?;
                ns.config_map("parent", [("a", "b")])?;
                Ok(())
            }
        });
    app.deploy(&options).await?;
    create(&json!({"apiVersion":"v1","kind":"Secret",
        "metadata":{"name":"precious","namespace":ns,
            "ownerReferences":owned_by(&ns, "v1", "ConfigMap", "parent")},
        "stringData":{"password":"only-copy"}}));
    kubectl(&[
        "-n",
        &ns,
        "create",
        "secret",
        "generic",
        "loose",
        "--from-literal=a=b",
    ]);
    kubectl(&["-n", &ns, "create", "serviceaccount", "builder"]);
    create(
        &json!({"apiVersion":"v1","kind":"Secret","type":"kubernetes.io/service-account-token",
        "metadata":{"name":"builder-token","namespace":ns,
            "annotations":{"kubernetes.io/service-account.name":"builder"}}}),
    );
    create(
        &json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"istio-ca-root-cert",
        "namespace":ns,"labels":{"istio.io/config":"true"}},"data":{"root-cert.pem":"x"}}),
    );
    create(
        &json!({"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy",
        "metadata":{"name":"default-deny","namespace":ns},
        "spec":{"podSelector":{},"policyTypes":["Ingress"]}}),
    );
    create(&json!({"apiVersion":"v1","kind":"ResourceQuota",
        "metadata":{"name":"quota","namespace":ns},"spec":{"hard":{"pods":"50"}}}));
    create(&json!({"apiVersion":"v1","kind":"LimitRange",
        "metadata":{"name":"limits","namespace":ns},
        "spec":{"limits":[{"type":"Container","default":{"cpu":"500m"}}]}}));
    create(
        &json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding",
        "metadata":{"name":"team-view","namespace":ns},
        "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":"view"},
        "subjects":[{"kind":"Group","name":"team","apiGroup":"rbac.authorization.k8s.io"}]}),
    );
    let under_namespace = [
        format!("core/ConfigMap/{ns}/istio-ca-root-cert"),
        format!("core/LimitRange/{ns}/limits"),
        format!("core/ResourceQuota/{ns}/quota"),
        format!("core/Secret/{ns}/builder-token"),
        format!("core/Secret/{ns}/loose"),
        format!("core/ServiceAccount/{ns}/builder"),
        format!("networking.k8s.io/NetworkPolicy/{ns}/default-deny"),
        format!("rbac.authorization.k8s.io/RoleBinding/{ns}/team-view"),
    ];
    let plan = app.plan_destroy(&options).await?;
    let shown = plan.render(false);
    let said = |id: &str| -> Vec<String> {
        plan.change(id)
            .unwrap()
            .lines
            .iter()
            .map(|line| line.text(plan.change(id).unwrap().action))
            .collect()
    };
    assert_eq!(
        said("Namespace"),
        under_namespace
            .iter()
            .map(|address| format!("this also deletes {address}, not declared by this stack"))
            .collect::<Vec<_>>(),
        "{shown}"
    );
    assert_eq!(
        said("parent"),
        [format!(
            "this also deletes core/Secret/{ns}/precious, not declared by this stack"
        )],
        "{shown}"
    );
    for unnamed in ["kube-root-ca.crt", "ServiceAccount/{ns}/default", "/Event/"] {
        assert!(
            !shown.contains(&unnamed.replace("{ns}", &ns)),
            "{unnamed}: {shown}"
        );
    }
    app.destroy(&options).await?;
    wait_for("the namespace to go", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    Ok(())
}

/// Finding 1, through any number of links. A Deployment's ReplicaSet owns
/// its pod, a claim made by hand names the pod as owner, a Secret names the
/// claim and a ConfigMap the Secret. Removing the Deployment takes them
/// all: the claim holds data, so the removal is refused, with nothing
/// deleted, until the program says `.destroy()` on the Deployment; then
/// the plan names the claim, the Secret and the ConfigMap, and not the
/// ReplicaSet or the pod, and they go.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn an_owner_chain_is_followed_through_every_link() -> Result<()> {
    let ns = format!("chain-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |web: Option<bool>| {
        let name = ns.clone();
        Stack::new("chain")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::existing(&cx, name);
                    let labels = json!({"app": "web"});
                    let web_object = json!({"apiVersion":"apps/v1","kind":"Deployment",
                        "metadata":{"name":"web"},
                        "spec":{"replicas":1,"selector":{"matchLabels":labels},
                            "template":{"metadata":{"labels":labels},"spec":{
                                "terminationGracePeriodSeconds":1,
                                "containers":[{"name":"web","image":ALPINE,
                                    "command":["sh","-c",IDLE]}]}}}});
                    match web {
                        Some(true) => {
                            drop(ns.apply_with("web", web_object, RemovalPolicy::Destroy)?)
                        }
                        Some(false) => drop(ns.apply("web", web_object)?),
                        None => {}
                    }
                    Ok(())
                }
            })
    };
    app(Some(false)).deploy(&options).await?;
    let pod = || {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "pod",
            "-l",
            "app=web",
            "-o",
            "jsonpath={.items[*].metadata.name}",
        ])
    };
    wait_for("the pod", || pod().split_whitespace().count() == 1);
    let pod = pod();
    let mut notes = claim("notes");
    notes["metadata"]["namespace"] = json!(ns);
    notes["metadata"]["ownerReferences"] = owned_by(&ns, "v1", "Pod", &pod);
    create(&notes);
    let volume = super::bind(&ns, "notes");
    create(
        &json!({"apiVersion":"v1","kind":"Secret","metadata":{"name":"pinned","namespace":ns,
        "ownerReferences":owned_by(&ns, "v1", "PersistentVolumeClaim", "notes")},
        "stringData":{"a":"b"}}),
    );
    create(
        &json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"copied","namespace":ns,
        "ownerReferences":owned_by(&ns, "v1", "Secret", "pinned")},"data":{"a":"b"}}),
    );
    let chain = ["pvc/notes", "secret/pinned", "cm/copied", "deployment/web"];
    let before: Vec<String> = chain.iter().map(|object| uid(&ns, object)).collect();
    let error = app(None).plan(&options).await.unwrap_err().to_string();
    assert!(app(None).deploy(&options).await.is_err());
    assert_eq!(
        error,
        format!(
            "web: this plan deletes apps/Deployment/{ns}/web, which takes with it core/PersistentVolume/-/{volume} (the data in it), which this stack does not declare. Declare web again with .destroy() to delete it with whatever it holds, or with .retain() to keep it, and deploy that first: a removal reads that choice from state"
        )
    );
    let after: Vec<String> = chain.iter().map(|object| uid(&ns, object)).collect();
    assert_eq!(after, before);

    app(Some(true)).deploy(&options).await?;
    let plan = app(None).plan(&options).await?;
    let change = plan.change("web").unwrap();
    let said: Vec<String> = change
        .lines
        .iter()
        .map(|line| line.text(change.action))
        .collect();
    assert_eq!(
        said,
        [
            format!("this also deletes core/ConfigMap/{ns}/copied, not declared by this stack"),
            format!(
                "this also deletes core/PersistentVolumeClaim/{ns}/notes, not declared by this stack"
            ),
            format!("this also deletes core/Secret/{ns}/pinned, not declared by this stack"),
            format!(
                "this also deletes core/PersistentVolume/-/{volume}, not declared by this stack, and the data in it"
            ),
        ],
        "{}",
        plan.render(false)
    );
    app(None).deploy(&options).await?;
    for object in ["cm/copied", "secret/pinned", "pvc/notes"] {
        wait_for(object, || !present(&ns, object));
    }
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding 2. A namespace's `.destroy()` is its own word: a StatefulSet
/// declared in it without one is kept on removal as before, so removing
/// it alone deletes no claim, and a destroy of the stage with it declared
/// is refused, naming both, with advice that the next plan accepts.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_namespaces_word_is_not_handed_to_what_is_in_it() -> Result<()> {
    let ns = format!("ownword-{}", std::process::id());
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |db: bool| {
        let name = ns.clone();
        Stack::new("ownword")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?.destroy();
                    ns.config_map("page", [("a", "b")])?;
                    if db {
                        let labels = json!({"app":"db"});
                        ns.apply("db", json!({"apiVersion":"apps/v1","kind":"StatefulSet",
                            "metadata":{"name":"db"},
                            "spec":{"replicas":1,"serviceName":"db","selector":{"matchLabels":labels},
                                "persistentVolumeClaimRetentionPolicy":{"whenDeleted":"Delete","whenScaled":"Retain"},
                                "template":{"metadata":{"labels":labels},"spec":{
                                    "terminationGracePeriodSeconds":1,"containers":[
                                    {"name":"db","image":ALPINE,"command":["sh","-c",IDLE],
                                        "volumeMounts":[{"name":"files","mountPath":"/files"}]}]}},
                                "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                                    "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}}))?;
                    }
                    Ok(())
                }
            })
    };
    app(true).deploy(&options).await?;
    wait_for("the claim", || {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "pvc",
            "files-db-0",
            "--ignore-not-found",
            "-o",
            "jsonpath={.status.phase}",
        ]) == "Bound"
    });
    let error =
        refused_and_nothing_goes(&app(true), &ns, &["pvc/files-db-0", "statefulset/db"]).await;
    assert_eq!(
        error,
        format!(
            "Namespace: this plan deletes core/Namespace/-/{ns}, which takes apps/StatefulSet/{ns}/db with it, and the plan keeps that object as db: it would call kept what it deletes. Deploy Namespace with .retain() first, or deploy db with .destroy() first, so that it goes too"
        )
    );
    // Removing the StatefulSet alone forgets it: no claim goes.
    let plan = app(false).plan(&options).await?;
    assert_eq!(plan.change("db").unwrap().action, Action::Forget);
    let claim = uid(&ns, "pvc/files-db-0");
    app(false).deploy(&options).await?;
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert_eq!(uid(&ns, "pvc/files-db-0"), claim);
    assert!(present(&ns, "statefulset/db"));
    // Now it is the stack's no longer, and the namespace's word takes it,
    // named, with the claim the StatefulSet owns and its volume.
    let shown = app(false).plan_destroy(&options).await?.render(false);
    let volume = kubectl(&[
        "-n",
        &ns,
        "get",
        "pvc",
        "files-db-0",
        "-o",
        "jsonpath={.spec.volumeName}",
    ]);
    for address in [
        format!("apps/StatefulSet/{ns}/db, not declared by this stack"),
        format!("core/PersistentVolumeClaim/{ns}/files-db-0, not declared by this stack\n"),
        format!("core/PersistentVolume/-/{volume}, not declared by this stack, and the data in it"),
    ] {
        assert!(
            shown.contains(&format!("this also deletes {address}")),
            "{address}: {shown}"
        );
    }
    app(false).destroy(&options).await?;
    wait_for("the namespace to go", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    Ok(())
}

/// Findings 3 and 8. A Deployment with a generic ephemeral volume, whose
/// claim template says only what a person would, deploys; its claim is
/// scratch, made for its pod, and goes as a rollout takes it: removing
/// the Deployment, changing its selector and destroying the stage each go
/// through without naming it.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_deployment_with_an_ephemeral_volume_is_ordinary_work() -> Result<()> {
    let ns = format!("scratch-{}", std::process::id());
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |web: Option<&'static str>| {
        let name = ns.clone();
        Stack::new("scratch")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    ns.config_map("page", [("a", "b")])?;
                    if let Some(selector) = web {
                        ns.apply("web", with_scratch(selector))?;
                    }
                    Ok(())
                }
            })
    };
    app(Some("one")).deploy(&options).await?;
    wait_for("the scratch claim", || claims(&ns).len() == 1);
    assert!(app(Some("one")).plan(&options).await?.is_noop());

    let quiet = |shown: &str| {
        assert!(!shown.contains("PersistentVolume"), "{shown}");
        assert!(!shown.contains("this also deletes"), "{shown}");
    };
    quiet(&app(None).plan(&options).await?.render(false));
    let replaced = app(Some("two")).plan(&options).await?;
    assert_eq!(replaced.change("web").unwrap().action, Action::Replace);
    quiet(&replaced.render(false));
    let before = claims(&ns);
    app(Some("two")).deploy(&options).await?;
    wait_for("a new scratch claim", || {
        let now = claims(&ns);
        now.len() == 1 && now != before
    });
    quiet(&app(Some("two")).plan_destroy(&options).await?.render(false));
    app(Some("two")).destroy(&options).await?;
    wait_for("the namespace to go", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    Ok(())
}

/// Finding 3. A dev session on a cluster it reuses deploys into it and
/// destroys what it deployed when it ends, whatever someone put in its
/// namespace meanwhile, and the next session starts.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_dev_session_on_a_reused_cluster_cleans_up_and_starts_again() -> Result<()> {
    let stack = format!("reused{}", std::process::id());
    let app = Stack::new(stack.clone()).program(move |cx| async move {
        let ns = Namespace::stage(&cx)?;
        ns.config_map("page", [("a", "b")])?;
        let labels = json!({"app":"db"});
        ns.apply("db", json!({"apiVersion":"apps/v1","kind":"StatefulSet","metadata":{"name":"db"},
            "spec":{"replicas":1,"serviceName":"db","selector":{"matchLabels":labels},
                "template":{"metadata":{"labels":labels},"spec":{"terminationGracePeriodSeconds":1,
                    "containers":[{"name":"db","image":ALPINE,"command":["sh","-c",IDLE],
                        "volumeMounts":[{"name":"files","mountPath":"/files"}]}]}},
                "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                    "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}}))?;
        Ok(())
    });
    let ns = format!("{stack}-dev");
    let session = MemoryState::new();
    app.deploy_dev("dev", Kubernetes::context(context()), &session)
        .await?;
    wait_for("the claim", || claims(&ns).len() == 1);
    kubectl(&[
        "-n",
        &ns,
        "create",
        "secret",
        "generic",
        "scratch",
        "--from-literal=a=b",
    ]);
    app.destroy_dev_document("dev", Kubernetes::context(context()), &session)
        .await?;
    wait_for("the namespace to go", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    let next = MemoryState::new();
    app.deploy_dev("dev", Kubernetes::context(context()), &next)
        .await?;
    app.destroy_dev_document("dev", Kubernetes::context(context()), &next)
        .await?;
    wait_for("the namespace to go again", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    Ok(())
}

/// Deleting a cluster-scoped object other than a namespace or a definition
/// takes nothing with it: what names it as owner can be in any namespace,
/// so Spelter deletes it with `propagationPolicy: Orphan`, and a plan
/// names nothing. A ConfigMap made by hand that names a declared
/// ClusterRole as owner stays.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_cluster_scoped_object_takes_nothing_with_it() -> Result<()> {
    let ns = format!("orphan-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let role = format!("{ns}-reader");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |with: bool| {
        let role = role.clone();
        Stack::new("orphan")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let role = role.clone();
                async move {
                    if with {
                        cx.add(Object::new(
                            "role",
                            Manifest::new(json!({"apiVersion":"rbac.authorization.k8s.io/v1",
                                "kind":"ClusterRole","metadata":{"name":role},
                                "rules":[{"apiGroups":[""],"resources":["pods"],"verbs":["get"]}]}))?,
                        ));
                    }
                    Ok(())
                }
            })
    };
    app(true).deploy(&options).await?;
    create(
        &json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"follower","namespace":ns,
        "ownerReferences":owned_by_cluster("rbac.authorization.k8s.io/v1", "ClusterRole", "clusterrole", &role)},
        "data":{"a":"b"}}),
    );
    let follower = uid(&ns, "cm/follower");
    let shown = app(false).plan(&options).await?.render(false);
    assert!(!shown.contains("this also deletes"), "{shown}");
    app(false).deploy(&options).await?;
    assert!(kubectl(&["get", "clusterrole", &role, "--ignore-not-found"]).is_empty());
    wait_for("the owner reference to be dropped", || {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "cm",
            "follower",
            "-o",
            "jsonpath={.metadata.ownerReferences}",
        ])
        .is_empty()
    });
    assert_eq!(uid(&ns, "cm/follower"), follower);
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// One read of a namespace serves every deletion in it that a plan asks
/// about: destroying a stage of twelve ConfigMaps costs about the same
/// requests to the API server as a stage of one, beyond what each
/// deletion costs itself. Prints what a plan costs, for the docs.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn one_read_of_a_namespace_serves_every_deletion_in_it() -> Result<()> {
    let mut cost = Vec::new();
    for count in [1usize, 12] {
        let ns = format!("cost{count}-{}", std::process::id());
        let kubernetes = Kubernetes::context(context());
        let name = ns.clone();
        let app = Stack::new(format!("cost{count}"))
            .provide(kubernetes.clone())
            .state(MemoryState::new())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    for index in 0..count {
                        ns.config_map(&format!("page{index}"), [("a", "b")])?;
                    }
                    Ok(())
                }
            });
        let options = Options::stage("test");
        app.deploy(&options).await?;
        // Warm: the session and the discovery of the kinds declared.
        app.plan_destroy(&options).await?;
        let mut requests = Vec::new();
        let mut times = Vec::new();
        for _ in 0..5 {
            let before = kubernetes.requests().await?;
            let started = std::time::Instant::now();
            app.plan_destroy(&options).await?;
            times.push(started.elapsed());
            requests.push(kubernetes.requests().await? - before);
        }
        times.sort();
        requests.sort();
        let noop_before = kubernetes.requests().await?;
        let started = std::time::Instant::now();
        app.plan(&options).await?;
        let noop = (
            kubernetes.requests().await? - noop_before,
            started.elapsed(),
        );
        println!(
            "destroying a stage of {count} ConfigMaps in a dedicated namespace: {} requests, {:?} (the median of five); planning it unchanged: {} requests, {:?}",
            requests[2], times[2], noop.0, noop.1
        );
        cost.push((count, requests[2]));
        app.destroy(&options).await?;
    }
    let (one, twelve) = (cost[0].1, cost[1].1);
    // Each deletion reads its own object; none reads the namespace again.
    let per_deletion = (twelve - one) / 11;
    println!("each further deletion: {per_deletion} requests");
    assert!(per_deletion <= 4, "{cost:?}");
    Ok(())
}

/// Finding 8, the other way: what the API server fills in by default is
/// not a change after admission, but what an admission policy changes
/// still is, though it sets a field the program never declared.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_change_by_admission_is_refused_where_a_default_is_not() -> Result<()> {
    let ns = format!("mutated-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    kubectl(&["label", "namespace", &ns, &format!("spelter-test={ns}")]);
    let policy = format!("{ns}-share");
    create(
        &json!({"apiVersion":"admissionregistration.k8s.io/v1","kind":"MutatingAdmissionPolicy",
        "metadata":{"name":policy},
        "spec":{"matchConstraints":{"resourceRules":[{"apiGroups":["apps"],"apiVersions":["v1"],
                "operations":["CREATE","UPDATE"],"resources":["deployments"]}]},
            "failurePolicy":"Fail","reinvocationPolicy":"Never",
            "mutations":[{"patchType":"ApplyConfiguration","applyConfiguration":{"expression":
                "Object{spec: Object.spec{template: Object.spec.template{spec: Object.spec.template.spec{shareProcessNamespace: true}}}}"}}]}}),
    );
    create(
        &json!({"apiVersion":"admissionregistration.k8s.io/v1","kind":"MutatingAdmissionPolicyBinding",
        "metadata":{"name":policy},
        "spec":{"policyName":policy,"matchResources":{"namespaceSelector":{"matchLabels":{"spelter-test":ns}}}}}),
    );
    let name = ns.clone();
    let app = Stack::new("mutated")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                Namespace::existing(&cx, name).apply("web", with_scratch("one"))?;
                Ok(())
            }
        });
    let options = Options::stage("test");
    // The policy takes a moment to reach admission.
    wait_for("the policy to mutate", || {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut web = with_scratch("one");
        web["metadata"]["namespace"] = json!(ns);
        serde_json::to_writer(&file, &web).unwrap();
        kubectl(&[
            "create",
            "--dry-run=server",
            "-o",
            "jsonpath={.spec.template.spec.shareProcessNamespace}",
            "-f",
            file.path().to_str().unwrap(),
        ]) == "true"
    });
    let result = app.deploy(&options).await;
    kubectl(&["delete", "mutatingadmissionpolicybinding", &policy]);
    kubectl(&["delete", "mutatingadmissionpolicy", &policy]);
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("shareProcessNamespace has an undeclared change after admission"),
        "{error}"
    );
    assert!(!error.contains("volumeMode"), "{error}");
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding 2 of the guarantee review. A namespace takes what is in it,
/// and nothing that names it as owner outside it: Spelter deletes it with
/// `Orphan`, with the word or without. A ClusterRoleBinding, a ConfigMap
/// in another namespace and a volume that name it as owner stay, and the
/// plan names none of them.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_namespace_takes_only_what_is_in_it() -> Result<()> {
    for word in [false, true] {
        let ns = format!("alone{}-{}", u8::from(word), std::process::id());
        let other = format!("{ns}-other");
        kubectl(&["create", "namespace", &other]);
        let state = MemoryState::new();
        let options = Options::stage("test");
        let name = ns.clone();
        let app = Stack::new(format!("alone{}", u8::from(word)))
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    let ns = if word { ns.destroy() } else { ns };
                    ns.config_map("page", [("a", "b")])?;
                    Ok(())
                }
            });
        app.deploy(&options).await?;
        let owner = owned_by_cluster("v1", "Namespace", "namespace", &ns);
        create(
            &json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRoleBinding",
            "metadata":{"name":format!("{ns}-tenant"),"ownerReferences":owner},
            "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":"view"},
            "subjects":[{"kind":"Group","name":"tenant","apiGroup":"rbac.authorization.k8s.io"}]}),
        );
        create(&json!({"apiVersion":"v1","kind":"ConfigMap",
            "metadata":{"name":"copied","namespace":other,"ownerReferences":owner},"data":{"a":"b"}}));
        create(&json!({"apiVersion":"v1","kind":"PersistentVolume",
            "metadata":{"name":format!("{ns}-volume"),"ownerReferences":owner},
            "spec":{"capacity":{"storage":"1Mi"},"accessModes":["ReadWriteOnce"],
                "persistentVolumeReclaimPolicy":"Retain","hostPath":{"path":format!("/tmp/{ns}")}}}));
        let shown = app_destroy_plan(&app).await?;
        assert!(
            !shown.contains("tenant") && !shown.contains("copied") && !shown.contains("volume"),
            "{shown}"
        );
        app.destroy(&options).await?;
        wait_for("the namespace to go", || {
            kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
        });
        std::thread::sleep(std::time::Duration::from_secs(5));
        assert!(
            !kubectl(&[
                "get",
                "clusterrolebinding",
                &format!("{ns}-tenant"),
                "--ignore-not-found"
            ])
            .is_empty()
        );
        assert!(present(&other, "cm/copied"));
        assert!(!kubectl(&["get", "pv", &format!("{ns}-volume"), "--ignore-not-found"]).is_empty());
        kubectl(&["delete", "clusterrolebinding", &format!("{ns}-tenant")]);
        kubectl(&["delete", "pv", &format!("{ns}-volume"), "--wait=false"]);
        kubectl(&["delete", "namespace", &other, "--wait=false"]);
    }
    Ok(())
}

async fn app_destroy_plan(app: &spelter::App) -> Result<String> {
    Ok(app
        .plan_destroy(&Options::stage("test"))
        .await?
        .render(false))
}

/// Finding 4 of the guarantee review. A definition takes its custom
/// resources, and nothing that names the definition itself as owner: the
/// API server does not honour `Orphan` on a definition's deletion, so
/// Spelter sets the `orphan` finalizer on it first. A ClusterRole that
/// names the definition as owner stays.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_definition_leaves_what_names_it_as_owner() -> Result<()> {
    let group = format!("leaves{}.spelter.test", std::process::id());
    let crd = format!("widgets.{group}");
    let role = format!("{group}-editor");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |with: bool| {
        let group = group.clone();
        Stack::new("leaves")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let group = group.clone();
                async move {
                    if with {
                        cx.add(
                            Object::new(
                                "widgets",
                                Manifest::new(json!({"apiVersion":"apiextensions.k8s.io/v1",
                                    "kind":"CustomResourceDefinition",
                                    "metadata":{"name":format!("widgets.{group}")},
                                    "spec":{"group":group,"scope":"Namespaced",
                                        "names":{"plural":"widgets","singular":"widget","kind":"Widget"},
                                        "versions":[{"name":"v1","served":true,"storage":true,
                                            "schema":{"openAPIV3Schema":{"type":"object",
                                                "x-kubernetes-preserve-unknown-fields":true}}}]}}))?,
                            )
                            .destroy(),
                        );
                    }
                    Ok(())
                }
            })
    };
    app(true).deploy(&options).await?;
    create(
        &json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole",
        "metadata":{"name":role,
            "ownerReferences":owned_by_cluster("apiextensions.k8s.io/v1", "CustomResourceDefinition", "crd", &crd)},
        "rules":[]}),
    );
    let shown = app(false).plan(&options).await?.render(false);
    assert!(!shown.contains(&role), "{shown}");
    app(false).deploy(&options).await?;
    assert!(kubectl(&["get", "crd", &crd, "--ignore-not-found"]).is_empty());
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert!(!kubectl(&["get", "clusterrole", &role, "--ignore-not-found"]).is_empty());
    kubectl(&["delete", "clusterrole", &role]);
    Ok(())
}

/// Finding 3 of the guarantee review. An admission policy that loosens a
/// field the API server also defaults, and the program does not declare,
/// is refused, as one that changes a declared field is: the defaults
/// Spelter knows stay authoritative, and only fields with no known
/// default are learned from the server's dry run, which went through the
/// same admission.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_policy_that_changes_a_known_default_is_refused() -> Result<()> {
    let ns = format!("loosened-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    kubectl(&["label", "namespace", &ns, &format!("spelter-test={ns}")]);
    let web = |mode: &str| {
        json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"web"},
            "spec":{"replicas":1,"selector":{"matchLabels":{"app":"web"}},
                "template":{"metadata":{"labels":{"app":"web"}},"spec":{"terminationGracePeriodSeconds":0,
                    "containers":[{"name":"c","image":ALPINE,"command":["sh","-c",IDLE],
                        "env":[{"name":"MODE","value":mode}],
                        "volumeMounts":[{"name":"creds","mountPath":"/creds"}]}],
                    "volumes":[{"name":"creds","secret":{"secretName":"creds","optional":true}}]}}}})
    };
    let state = MemoryState::new();
    let app = |mode: &'static str| {
        let name = ns.clone();
        Stack::new("loosened")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    Namespace::existing(&cx, name).apply("web", web(mode))?;
                    Ok(())
                }
            })
    };
    let options = Options::stage("test");
    app("a").deploy(&options).await?;
    let policy = format!("{ns}-loosen");
    create(
        &json!({"apiVersion":"admissionregistration.k8s.io/v1","kind":"MutatingAdmissionPolicy",
        "metadata":{"name":policy},
        "spec":{"matchConstraints":{"resourceRules":[{"apiGroups":["apps"],"apiVersions":["v1"],
                "operations":["CREATE","UPDATE"],"resources":["deployments"]}]},
            "failurePolicy":"Fail","reinvocationPolicy":"Never",
            "mutations":[{"patchType":"JSONPatch","jsonPatch":{"expression":
                "[JSONPatch{op: \"replace\", path: \"/spec/template/spec/volumes/0/secret/defaultMode\", value: 511}]"}}]}}),
    );
    create(
        &json!({"apiVersion":"admissionregistration.k8s.io/v1","kind":"MutatingAdmissionPolicyBinding",
        "metadata":{"name":policy},
        "spec":{"policyName":policy,"matchResources":{"namespaceSelector":{"matchLabels":{"spelter-test":ns}}}}}),
    );
    wait_for("the policy to mutate", || {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut probe = web("probe");
        probe["metadata"]["namespace"] = json!(ns);
        probe["metadata"]["name"] = json!("probe");
        serde_json::to_writer(&file, &probe).unwrap();
        kubectl(&[
            "create",
            "--dry-run=server",
            "-o",
            "jsonpath={.spec.template.spec.volumes[0].secret.defaultMode}",
            "-f",
            file.path().to_str().unwrap(),
        ]) == "511"
    });
    let result = app("b").deploy(&options).await;
    kubectl(&["delete", "mutatingadmissionpolicybinding", &policy]);
    kubectl(&["delete", "mutatingadmissionpolicy", &policy]);
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("volumes.creds.secret.defaultMode has an undeclared change after admission"),
        "{error}"
    );
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}
