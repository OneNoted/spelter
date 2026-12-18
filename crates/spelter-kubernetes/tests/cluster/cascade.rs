//! What Kubernetes deletes along with an object, against a real cluster:
//! every cascade a plan must name or refuse, and who may take an object.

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

fn definition(group: &str) -> Value {
    json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
        "metadata":{"name":format!("widgets.{group}")},
        "spec":{"group":group,"scope":"Namespaced",
            "names":{"plural":"widgets","singular":"widget","kind":"Widget"},
            "versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":
                {"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}})
}

fn widget(name: &str, ns: &str, group: &str) -> Value {
    json!({"apiVersion":format!("{group}/v1"),"kind":"Widget",
        "metadata":{"name":name,"namespace":ns},"spec":{"size":1}})
}

/// A StatefulSet with one claim template, `files`, whose claims go with
/// it when `when_deleted` says Delete.
fn stateful_set(when_deleted: Option<&str>) -> Value {
    let labels = json!({"app":"db"});
    let mut value = json!({"apiVersion":"apps/v1","kind":"StatefulSet",
        "metadata":{"name":"db"},
        "spec":{"replicas":1,"serviceName":"db","selector":{"matchLabels":labels},
            "template":{"metadata":{"labels":labels},"spec":{"containers":[
                {"name":"db","image":ALPINE,"command":["sh","-c",IDLE],
                    "volumeMounts":[{"name":"files","mountPath":"/files"}]}]}},
            "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}});
    if let Some(policy) = when_deleted {
        value["spec"]["persistentVolumeClaimRetentionPolicy"] =
            json!({"whenDeleted": policy, "whenScaled": "Retain"});
    }
    value
}

fn gone(ns: &str, object: &str) -> bool {
    !present(ns, object)
}

/// Finding 1, a definition. Deleting a CustomResourceDefinition deletes
/// every custom resource of it. One the plan keeps refuses the deletion,
/// naming both, and nothing goes. One the stack does not declare goes only
/// with the program's word on the definition, and the plan names it.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_definition_takes_its_custom_resources_and_refuses_one_it_keeps() -> Result<()> {
    let ns = format!("defs-{}", std::process::id());
    let group = format!("{ns}.spelter.test");
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |keep: bool| {
        let (ns, group) = (ns.clone(), group.clone());
        Stack::new("defs")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let (ns, group) = (ns.clone(), group.clone());
                async move {
                    let definition = cx.add(
                        Object::new("definition", Manifest::new(definition(&group))?).destroy(),
                    );
                    if keep {
                        cx.add(
                            Object::new("widget", Manifest::new(widget("kept", &ns, &group))?)
                                .after([definition.name.clone()])
                                .definition(definition.name.clone())
                                .retain(),
                        );
                    }
                    Ok(())
                }
            })
    };
    app(true).deploy(&options).await?;
    let crd = format!("apiextensions.k8s.io/CustomResourceDefinition/-/widgets.{group}");
    let kept = format!("{group}/Widget/{ns}/kept");
    let before = uid(&ns, &format!("widgets.{group}/kept"));
    let error = app(true)
        .plan_destroy(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(app(true).destroy(&options).await.is_err());
    for words in [&crd, &kept, "the plan keeps that object as widget"] {
        assert!(error.contains(words), "{words}: {error}");
    }
    assert_eq!(uid(&ns, &format!("widgets.{group}/kept")), before);

    // Forgotten, the custom resource is one the stack does not declare,
    // and the definition, which may take what it holds, names it.
    app(false).deploy(&options).await?;
    let plan = app(false).plan_destroy(&options).await?;
    let shown = plan.render(false);
    assert!(
        shown.contains(&format!(
            "this also deletes {kept}, not declared by this stack"
        )),
        "{shown}"
    );
    app(false).destroy(&options).await?;
    wait_for("the definition to go", || {
        kubectl(&[
            "get",
            "crd",
            &format!("widgets.{group}"),
            "--ignore-not-found",
        ])
        .is_empty()
    });
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding 1, a StatefulSet that deletes its claims. One the program keeps
/// refuses the deletion, naming both; once forgotten, it goes only with the
/// program's word on the StatefulSet, named with the data and the volume
/// it takes.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_stateful_set_that_deletes_its_claims_refuses_one_it_keeps() -> Result<()> {
    let ns = format!("stsclaims-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |declared: bool| {
        let name = ns.clone();
        Stack::new("stsclaims")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::existing(&cx, name);
                    if declared {
                        ns.apply("files", claim("files-db-0"))?;
                    }
                    ns.apply_with("db", stateful_set(Some("Delete")), RemovalPolicy::Destroy)?;
                    Ok(())
                }
            })
    };
    app(true).deploy(&options).await?;
    let owners = || {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "pvc",
            "files-db-0",
            "-o",
            "jsonpath={.metadata.ownerReferences[*].kind} {.status.phase}",
        ])
    };
    wait_for("the claim to be the StatefulSet's and bound", || {
        owners() == "StatefulSet Bound"
    });
    let address = format!("core/PersistentVolumeClaim/{ns}/files-db-0");
    let before = uid(&ns, "pvc/files-db-0");
    let error = app(true)
        .plan_destroy(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(app(true).destroy(&options).await.is_err());
    for words in [
        format!("apps/StatefulSet/{ns}/db"),
        address.clone(),
        "the plan keeps that object as files".to_owned(),
    ] {
        assert!(error.contains(&words), "{words}: {error}");
    }
    assert_eq!(uid(&ns, "pvc/files-db-0"), before);
    assert!(present(&ns, "statefulset/db"));

    app(false).deploy(&options).await?;
    let plan = app(false).plan_destroy(&options).await?;
    let shown = plan.render(false);
    assert!(
        shown.contains(&format!(
            "this also deletes {address}, not declared by this stack, and the data in its volume"
        )),
        "{shown}"
    );
    let volume = kubectl(&[
        "-n",
        &ns,
        "get",
        "pvc",
        "files-db-0",
        "-o",
        "jsonpath={.spec.volumeName}",
    ]);
    assert!(
        shown.contains(&format!(
            "this also deletes core/PersistentVolume/-/{volume}, not declared by this stack, and the storage behind it"
        )),
        "{shown}"
    );
    app(false).destroy(&options).await?;
    wait_for("the claim to go with its StatefulSet", || {
        gone(&ns, "pvc/files-db-0")
    });
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding 1, a claim an object owns, as an operator's database owns its
/// claim. Removing the object would have Kubernetes collect the claim: the
/// plan is refused, naming it, until the program says on the object that it
/// may go with what it holds; then the plan names the claim, and it goes.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_claim_an_object_owns_goes_with_it_only_with_the_programs_word() -> Result<()> {
    let ns = format!("owned-{}", std::process::id());
    let group = format!("{ns}.spelter.test");
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |database: Option<bool>| {
        let (ns, group) = (ns.clone(), group.clone());
        Stack::new("owned")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let (ns, group) = (ns.clone(), group.clone());
                async move {
                    let definition = cx.add(Object::new(
                        "definition",
                        Manifest::new(definition(&group))?,
                    ));
                    if let Some(destroy) = database {
                        let object = Object::new(
                            "database",
                            Manifest::new(widget("database", &ns, &group))?,
                        )
                        .after([definition.name.clone()])
                        .definition(definition.name.clone());
                        cx.add(if destroy { object.destroy() } else { object });
                    }
                    Ok(())
                }
            })
    };
    app(Some(false)).deploy(&options).await?;
    let owner = uid(&ns, &format!("widgets.{group}/database"));
    let mut data = claim("database-data");
    data["metadata"]["namespace"] = json!(ns);
    data["metadata"]["ownerReferences"] = json!([{"apiVersion":format!("{group}/v1"),
        "kind":"Widget","name":"database","uid":owner,"controller":true}]);
    create(&data);
    let address = format!("core/PersistentVolumeClaim/{ns}/database-data");

    let error = app(None).plan(&options).await.unwrap_err().to_string();
    assert!(app(None).deploy(&options).await.is_err());
    for words in [
        format!("{group}/Widget/{ns}/database"),
        format!("{address}, which this stack does not declare"),
        "Declare database again with .destroy()".to_owned(),
    ] {
        assert!(error.contains(&words), "{words}: {error}");
    }
    assert!(present(&ns, "pvc/database-data"));

    app(Some(true)).deploy(&options).await?;
    let plan = app(None).plan(&options).await?;
    let shown = plan.render(false);
    assert!(
        shown.contains(&format!(
            "this also deletes {address}, not declared by this stack, and the data in its volume"
        )),
        "{shown}"
    );
    app(None).deploy(&options).await?;
    wait_for("the owned claim to be collected", || {
        gone(&ns, "pvc/database-data")
    });
    kubectl(&["delete", "crd", &format!("widgets.{group}"), "--wait=false"]);
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding 2. Taking back a namespace this stage kept is one write: when
/// the cluster refuses it, the namespace is as it was, and once the cluster
/// allows it, `--adopt` takes it back. A policy that refuses the dry run
/// too refuses the plan, before anything is written.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_take_back_the_cluster_refuses_leaves_the_object_as_it_was() -> Result<()> {
    let ns = format!("stuck-{}", std::process::id());
    let name = ns.clone();
    let options = Options::stage("test");
    let adopting = Options {
        adopt: true,
        ..Options::stage("test")
    };
    let app = Stack::new("stuck")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?;
                ns.apply("data", claim("data"))?;
                Ok(())
            }
        });
    app.deploy(&options).await?;
    app.destroy(&options).await?;
    let namespace = namespace_uid(&ns);
    let ownership = || {
        kubectl(&[
            "get",
            "namespace",
            &ns,
            "--show-managed-fields",
            "-o",
            "jsonpath={.metadata.annotations.spelter\\.run/owner} {range .metadata.managedFields[*]}{.manager}/{.operation};{end}",
        ])
    };
    let policy = |name: &str, writes_only: bool| {
        let dry = if writes_only {
            "request.dryRun || "
        } else {
            ""
        };
        let expression = format!(
            "{dry}object.metadata.name != '{ns}' || (object.metadata.annotations['spelter.run/owner'] == oldObject.metadata.annotations['spelter.run/owner'] && !(has(object.metadata.labels) && 'probe' in object.metadata.labels))"
        );
        [
            json!({"apiVersion":"admissionregistration.k8s.io/v1","kind":"ValidatingAdmissionPolicy",
                "metadata":{"name":name},"spec":{"failurePolicy":"Fail",
                "matchConstraints":{"resourceRules":[{"apiGroups":[""],"apiVersions":["v1"],
                    "operations":["UPDATE"],"resources":["namespaces"]}]},
                "validations":[{"expression":expression,
                    "message":format!("the owner of {ns} is frozen")}]}}),
            json!({"apiVersion":"admissionregistration.k8s.io/v1",
                "kind":"ValidatingAdmissionPolicyBinding","metadata":{"name":name},
                "spec":{"policyName":name,"validationActions":["Deny"]}}),
        ]
    };
    // A label the policy refuses tells when it is in force.
    let enforced = || {
        let labelled = Command::new("kubectl")
            .args([
                "--context",
                &context(),
                "label",
                "namespace",
                &ns,
                "probe=1",
            ])
            .output()
            .unwrap();
        if labelled.status.success() {
            kubectl(&["label", "namespace", &ns, "probe-"]);
        }
        !labelled.status.success()
    };
    let freeze = |writes_only: bool| {
        let name = format!("freeze-{ns}");
        for object in policy(&name, writes_only) {
            create(&object);
        }
        wait_for("the policy", enforced);
        name
    };
    let thaw = |name: &str| {
        kubectl(&["delete", "validatingadmissionpolicybinding", name]);
        kubectl(&["delete", "validatingadmissionpolicy", name]);
        wait_for("the policy to go", || !enforced());
    };

    // Refused only when written: the plan passes, the take-back is refused
    // with the policy's reason, and nothing of it is written.
    let name = freeze(true);
    let before = ownership();
    app.plan(&adopting).await?;
    let error = app.deploy(&adopting).await.unwrap_err().to_string();
    for words in [
        format!("ValidatingAdmissionPolicy '{name}'"),
        format!("the owner of {ns} is frozen"),
    ] {
        assert!(error.contains(&words), "{words}: {error}");
    }
    assert!(!error.contains("cannot change  in place"), "{error}");
    assert_eq!(ownership(), before, "{error}");
    thaw(&name);

    // Refused at the dry run too: the plan says so before any write.
    let name = freeze(false);
    let before = ownership();
    let error = app.plan(&adopting).await.unwrap_err().to_string();
    assert!(
        error.contains(&format!("the owner of {ns} is frozen")),
        "{error}"
    );
    assert_eq!(ownership(), before, "{error}");
    thaw(&name);

    app.deploy(&adopting).await?;
    assert_eq!(namespace_uid(&ns), namespace);
    assert!(app.plan(&options).await?.is_noop());
    app.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding 3. Another stack's object that someone recreated by hand keeps
/// its annotations and loses the record of who set them. The annotations
/// still say whose it is: it is refused while planning, with `--adopt` and
/// without, and nothing else of the deploy is written.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn another_stacks_object_recreated_by_hand_is_refused_while_planning() -> Result<()> {
    let ns = format!("remade-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let options = Options::stage("test");
    let adopting = Options {
        adopt: true,
        ..Options::stage("test")
    };
    let stack = |name: &'static str, side: bool| {
        let namespace = ns.clone();
        Stack::new(name)
            .provide(Kubernetes::context(context()))
            .state(MemoryState::new())
            .program(move |cx| {
                let namespace = namespace.clone();
                async move {
                    let ns = Namespace::existing(&cx, namespace);
                    if side {
                        ns.config_map("side", [("a", "b")])?;
                    }
                    ns.config_map("shared", [("a", "b")])?;
                    Ok(())
                }
            })
    };
    stack("first", false).deploy(&options).await?;
    let mut exported: Value =
        serde_json::from_str(&kubectl(&["-n", &ns, "get", "cm", "shared", "-o", "json"]))?;
    for field in [
        "uid",
        "resourceVersion",
        "creationTimestamp",
        "managedFields",
    ] {
        exported["metadata"].as_object_mut().unwrap().remove(field);
    }
    kubectl(&["-n", &ns, "delete", "cm", "shared"]);
    create(&exported);
    let second = stack("second", true);
    for options in [&options, &adopting] {
        let error = second.plan(options).await.unwrap_err().to_string();
        assert!(error.contains("stack first, stage test"), "{error}");
        assert!(second.deploy(options).await.is_err());
    }
    assert!(!present(&ns, "cm/side"));
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Findings 8 and 1, a namespace. Everything someone made in it goes with
/// it: a Secret made by hand, a StatefulSet and its claim, and a custom
/// resource, none of which the stack declares. Without the program's word
/// on the namespace the stage's destroy is refused, naming each, and a plan
/// that turns its retention off says so instead of what would go. With the
/// word, a plan says what its removal will take, and the destroy names each
/// and takes them. What Kubernetes makes by itself, and the pods the
/// StatefulSet owns, are not named.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_someone_made_in_a_namespace_goes_with_it_only_with_the_programs_word() -> Result<()> {
    let ns = format!("undeclared-{}", std::process::id());
    let group = format!("{ns}.spelter.test");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |removal: RemovalPolicy| {
        let name = ns.clone();
        Stack::new("undeclared")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    let ns = match removal {
                        RemovalPolicy::Destroy => ns.destroy(),
                        RemovalPolicy::Retain => ns.retain(),
                        RemovalPolicy::Protect => ns.protect(),
                    };
                    ns.config_map("page", [("greeting", "hello")])?;
                    Ok(())
                }
            })
    };
    let plain = |state: &MemoryState| {
        let name = ns.clone();
        Stack::new("undeclared")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    ns.config_map("page", [("greeting", "hello")])?;
                    Ok(())
                }
            })
    };
    app(RemovalPolicy::Retain).deploy(&options).await?;
    create(&definition(&group));
    wait_for("the definition", || {
        kubectl(&[
            "get",
            "crd",
            &format!("widgets.{group}"),
            "-o",
            "jsonpath={.status.conditions[?(@.type=='Established')].status}",
        ]) == "True"
    });
    create(&widget("theirs", &ns, &group));
    kubectl(&[
        "-n",
        &ns,
        "create",
        "secret",
        "generic",
        "token",
        "--from-literal=a=b",
    ]);
    let mut set = stateful_set(None);
    set["metadata"]["namespace"] = json!(ns);
    create(&set);
    wait_for("the StatefulSet's claim", || present(&ns, "pvc/files-db-0"));
    let undeclared = [
        format!("core/Secret/{ns}/token"),
        format!("apps/StatefulSet/{ns}/db"),
        format!("core/PersistentVolumeClaim/{ns}/files-db-0"),
        format!("{group}/Widget/{ns}/theirs"),
    ];
    let unnamed = [
        "kube-root-ca.crt".to_owned(),
        format!("core/ServiceAccount/{ns}/default"),
        "/Event/".to_owned(),
        "/Pod/".to_owned(),
        "ControllerRevision".to_owned(),
        "EndpointSlice".to_owned(),
    ];

    // Retention off, no word: the plan only informs, and says the removal
    // will be refused.
    let shown = plain(&state).plan(&options).await?.render(false);
    for address in &undeclared {
        assert!(
            shown.contains(&format!(
                "removing it then is refused: it would also delete {address}, which this stack does not declare"
            )),
            "{address}: {shown}"
        );
    }
    assert!(!shown.contains("removing it then also deletes"), "{shown}");
    plain(&state).deploy(&options).await?;
    let started = std::time::Instant::now();
    let error = refused_and_nothing_goes(
        &plain(&state),
        &ns,
        &[
            "secret/token",
            "statefulset/db",
            "pvc/files-db-0",
            &format!("widgets.{group}/theirs"),
        ],
    )
    .await;
    println!(
        "a namespace's contents, read twice over: {:?}; kinds the deployer may list in a namespace: {}",
        started.elapsed(),
        kubectl(&[
            "api-resources",
            "--namespaced=true",
            "--verbs=list",
            "-o",
            "name"
        ])
        .lines()
        .count()
    );
    for address in &undeclared {
        assert!(error.contains(address.as_str()), "{address}: {error}");
    }
    for words in &unnamed {
        assert!(!error.contains(words.as_str()), "{words}: {error}");
    }

    // The word on the namespace: what its removal will take.
    let shown = app(RemovalPolicy::Destroy)
        .plan(&options)
        .await?
        .render(false);
    assert!(
        shown.contains("deleted on removal, with whatever it holds"),
        "{shown}"
    );
    for address in &undeclared {
        assert!(
            shown.contains(&format!(
                "removing it then also deletes {address}, not declared by this stack"
            )),
            "{address}: {shown}"
        );
    }
    app(RemovalPolicy::Destroy).deploy(&options).await?;
    let plan = app(RemovalPolicy::Destroy).plan_destroy(&options).await?;
    let shown = plan.render(false);
    for address in &undeclared {
        assert!(
            shown.contains(&format!(
                "this also deletes {address}, not declared by this stack"
            )),
            "{address}: {shown}"
        );
    }
    for words in &unnamed {
        assert!(!shown.contains(words.as_str()), "{words}: {shown}");
    }
    app(RemovalPolicy::Destroy).destroy(&options).await?;
    wait_for("the namespace to go", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    kubectl(&["delete", "crd", &format!("widgets.{group}"), "--wait=false"]);
    Ok(())
}

/// Finding 9. Deleting a claim deletes the volume bound to it when the
/// volume's reclaim policy is Delete. A volume the plan keeps refuses the
/// claim's deletion, naming both; one the stack does not declare goes with
/// the claim the program let go, and the plan names it.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_volume_a_claim_deletes_is_kept_or_named() -> Result<()> {
    let ns = format!("volumes-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let volume = format!("{ns}-volume");
    let app = |bound: bool, later: bool| {
        let (name, volume) = (ns.clone(), volume.clone());
        Stack::new("volumes")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let (name, volume) = (name.clone(), volume.clone());
                async move {
                    cx.add(Object::new(
                        "volume",
                        Manifest::new(json!({"apiVersion":"v1","kind":"PersistentVolume",
                            "metadata":{"name":volume},
                            "spec":{"capacity":{"storage":"1Mi"},"accessModes":["ReadWriteOnce"],
                                "persistentVolumeReclaimPolicy":"Delete","storageClassName":"",
                                "hostPath":{"path":format!("/tmp/{volume}")}}}))?,
                    ));
                    let ns = Namespace::existing(&cx, name);
                    if bound {
                        let mut bound = claim("bound");
                        bound["spec"]["volumeName"] = json!(volume);
                        bound["spec"]["storageClassName"] = json!("");
                        ns.apply_with("bound", bound, RemovalPolicy::Destroy)?;
                    }
                    if later {
                        ns.apply_with("later", claim("later"), RemovalPolicy::Destroy)?;
                    }
                    Ok(())
                }
            })
    };
    app(true, true).deploy(&options).await?;
    let phase = |claim: &str| {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "pvc",
            claim,
            "-o",
            "jsonpath={.status.phase}",
        ])
    };
    wait_for("the claim to bind its volume", || phase("bound") == "Bound");
    let error = app(false, true)
        .plan(&options)
        .await
        .unwrap_err()
        .to_string();
    for words in [
        format!("core/PersistentVolumeClaim/{ns}/bound"),
        format!("core/PersistentVolume/-/{volume}"),
        "the plan declares that object as volume".to_owned(),
    ] {
        assert!(error.contains(&words), "{words}: {error}");
    }
    assert!(present(&ns, "pvc/bound"));

    // A volume the cluster made for a claim, bound by a pod that uses it.
    let overrides = json!({"spec":{"containers":[{"name":"binder","image":ALPINE,
        "command":["true"],"volumeMounts":[{"name":"d","mountPath":"/d"}]}],
        "volumes":[{"name":"d","persistentVolumeClaim":{"claimName":"later"}}]}});
    kubectl(&[
        "-n",
        &ns,
        "run",
        "binder",
        "--image",
        ALPINE,
        "--restart=Never",
        &format!("--overrides={overrides}"),
    ]);
    wait_for("the claim to be bound", || phase("later") == "Bound");
    kubectl(&["-n", &ns, "delete", "pod", "binder", "--wait=false"]);
    let made = kubectl(&[
        "-n",
        &ns,
        "get",
        "pvc",
        "later",
        "-o",
        "jsonpath={.spec.volumeName}",
    ]);
    let plan = app(true, false).plan(&options).await?;
    let shown = plan.render(false);
    assert!(
        shown.contains(&format!(
            "this also deletes core/PersistentVolume/-/{made}, not declared by this stack, and the storage behind it"
        )),
        "{shown}"
    );
    app(true, false).deploy(&options).await?;
    wait_for("the volume to go with its claim", || {
        kubectl(&["get", "pv", &made, "--ignore-not-found"]).is_empty()
    });
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    kubectl(&["delete", "pv", &volume, "--wait=false"]);
    Ok(())
}

/// Finding 7. A deployer that may not list one kind of object cannot see
/// all that a namespace would take: the plan does not fail on it, it is
/// refused, saying what could not be read, unless the program said the
/// namespace may go with whatever it holds; then the plan says that what
/// could not be read goes too.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_the_deployer_may_not_list_needs_the_programs_word() -> Result<()> {
    let ns = format!("forbidden-{}", std::process::id());
    let group = format!("{ns}.spelter.test");
    let deployer = format!("deployer-{}", std::process::id());
    create(&definition(&group));
    wait_for("the definition", || {
        kubectl(&[
            "get",
            "crd",
            &format!("widgets.{group}"),
            "-o",
            "jsonpath={.status.conditions[?(@.type=='Established')].status}",
        ]) == "True"
    });
    // Everything but the Widgets.
    let mut rules: Vec<Value> = kubectl(&["api-resources", "-o", "name"])
        .lines()
        .filter(|name| *name != format!("widgets.{group}"))
        .map(|name| {
            let (plural, group) = name.split_once('.').unwrap_or((name, ""));
            json!({"apiGroups":[group],"resources":[plural, format!("{plural}/*")],"verbs":["*"]})
        })
        .collect();
    rules.push(json!({"nonResourceURLs":["*"],"verbs":["get"]}));
    create(
        &json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole",
        "metadata":{"name":deployer},"rules":rules}),
    );
    kubectl(&["-n", "default", "create", "serviceaccount", &deployer]);
    kubectl(&[
        "create",
        "clusterrolebinding",
        &deployer,
        "--clusterrole",
        &deployer,
        "--serviceaccount",
        &format!("default:{deployer}"),
    ]);
    let token = kubectl(&[
        "-n",
        "default",
        "create",
        "token",
        &deployer,
        "--duration=1h",
    ]);
    let cluster: Value = serde_json::from_str(&kubectl(&[
        "config", "view", "--raw", "--minify", "-o", "json",
    ]))?;
    let config = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(
        &config,
        &json!({"apiVersion":"v1","kind":"Config",
            "clusters":[{"name":"local","cluster":cluster["clusters"][0]["cluster"]}],
            "users":[{"name":"deployer","user":{"token":token.trim()}}],
            "contexts":[{"name":"deployer","context":{"cluster":"local","user":"deployer"}}],
            "current-context":"deployer"}),
    )?;
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |kubernetes: Kubernetes, destroy: bool| {
        let name = ns.clone();
        Stack::new("forbidden")
            .provide(kubernetes)
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    let ns = if destroy { ns.destroy() } else { ns };
                    ns.config_map("page", [("greeting", "hello")])?;
                    Ok(())
                }
            })
    };
    let restricted = |destroy| {
        app(
            Kubernetes::from_kubeconfig(config.path(), "deployer"),
            destroy,
        )
    };
    app(Kubernetes::context(context()), false)
        .deploy(&options)
        .await?;
    create(&widget("theirs", &ns, &group));
    let unseen = format!(
        "the Widget objects (widgets.{group}) in namespace {ns}, which this identity may not list"
    );
    let error = refused_and_nothing_goes(&restricted(false), &ns, &["cm/page"]).await;
    assert!(error.contains(&unseen), "{error}");
    assert!(present(&ns, &format!("widgets.{group}/theirs")));

    app(Kubernetes::context(context()), true)
        .deploy(&options)
        .await?;
    let plan = restricted(true).plan_destroy(&options).await?;
    let shown = plan.render(false);
    assert!(
        shown.contains(&format!(
            "this also deletes whatever is in what could not be read: {unseen}"
        )),
        "{shown}"
    );
    restricted(true).destroy(&options).await?;
    wait_for("the namespace to go", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    kubectl(&["delete", "clusterrolebinding", &deployer]);
    kubectl(&["delete", "clusterrole", &deployer]);
    kubectl(&["-n", "default", "delete", "serviceaccount", &deployer]);
    kubectl(&["delete", "crd", &format!("widgets.{group}"), "--wait=false"]);
    Ok(())
}

/// A namespace that Spelter did not write takes everything in it with it,
/// so it is never taken over, with `--adopt` or without, and nothing of the
/// deploy is written.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_namespace_spelter_did_not_write_is_never_taken() -> Result<()> {
    let ns = format!("notmine-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let name = ns.clone();
    let app = Stack::new("notmine")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?;
                ns.config_map("page", [("greeting", "hello")])?;
                Ok(())
            }
        });
    let adopting = Options {
        adopt: true,
        ..Options::stage("test")
    };
    for options in [&Options::stage("test"), &adopting] {
        let error = app.plan(options).await.unwrap_err().to_string();
        assert!(
            error.contains(&format!("held by whoever made namespace {ns}")),
            "{error}"
        );
        assert!(app.deploy(options).await.is_err());
    }
    assert!(!present(&ns, "cm/page"));
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// What goes with an object is read only for the object of the generation
/// a plan deletes. A namespace whose owner annotation someone changed is
/// no longer this stage's: the plan says so, and does not list what is in
/// it as if its deletion would take it.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_namespace_no_longer_ours_is_refused_for_that_not_for_what_it_holds() -> Result<()> {
    let ns = format!("changed-{}", std::process::id());
    let name = ns.clone();
    let app = Stack::new("changed")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?;
                ns.config_map("page", [("greeting", "hello")])?;
                Ok(())
            }
        });
    let options = Options::stage("test");
    app.deploy(&options).await?;
    kubectl(&[
        "-n",
        &ns,
        "create",
        "secret",
        "generic",
        "token",
        "--from-literal=a=b",
    ]);
    kubectl(&[
        "annotate",
        "namespace",
        &ns,
        "--overwrite",
        "spelter.run/owner=someone",
    ]);
    let error = refused_and_nothing_goes(&app, &ns, &["secret/token", "cm/page"]).await;
    assert!(error.contains("no longer owns its object"), "{error}");
    assert!(!error.contains("core/Secret"), "{error}");
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// A saved plan that deletes a namespace applies as it was reviewed. What
/// is in the namespace is read again when the plan is applied, in another
/// process or later, and is said in the same order every time, whatever
/// order the cluster's kinds are discovered in.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_saved_plan_that_deletes_a_namespace_applies_as_reviewed() -> Result<()> {
    let ns = format!("saved-{}", std::process::id());
    let name = ns.clone();
    let app = Stack::new("saved")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?.destroy();
                ns.config_map("page", [("greeting", "hello")])?;
                Ok(())
            }
        });
    let options = Options::stage("test");
    app.deploy(&options).await?;
    // Objects of several API groups, made by hand.
    kubectl(&[
        "-n",
        &ns,
        "create",
        "secret",
        "generic",
        "token",
        "--from-literal=a=b",
    ]);
    kubectl(&[
        "-n",
        &ns,
        "create",
        "role",
        "reader",
        "--verb=get",
        "--resource=pods",
    ]);
    kubectl(&[
        "-n",
        &ns,
        "create",
        "poddisruptionbudget",
        "budget",
        "--selector=app=x",
        "--min-available=1",
    ]);
    kubectl(&["-n", &ns, "create", "serviceaccount", "builder"]);
    create(
        &json!({"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy",
        "metadata":{"name":"quiet","namespace":ns},"spec":{"podSelector":{}}}),
    );
    for _ in 0..3 {
        let (_, saved) = app
            .review_document(spelter::Document::empty("saved", "test"), &options)
            .await?;
        let again = app
            .review_document(spelter::Document::empty("saved", "test"), &options)
            .await?
            .1;
        assert_eq!(
            serde_json::to_value(saved.changes())?,
            serde_json::to_value(again.changes())?
        );
    }
    let (_, saved) = app
        .review_document(spelter::Document::empty("saved", "test"), &options)
        .await?;
    app.apply_saved(&saved, saved.digest(), false).await?;
    wait_for("the namespace to go", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    Ok(())
}
