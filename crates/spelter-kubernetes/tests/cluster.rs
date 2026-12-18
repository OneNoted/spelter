//! Run only on a fresh cluster created by scripts/check kubernetes.

use std::process::Command;

use serde_json::json;
use spelter::{Action, MemoryState, Options, Result, Stack};
use spelter_kubernetes::{Kubernetes, Namespace};

#[path = "cluster/cascade.rs"]
mod cascade;
#[path = "cluster/tiers.rs"]
mod tiers;

fn context() -> String {
    let context = std::env::var("SPELTER_TEST_CLUSTER").expect("scripts/check kubernetes");
    assert!(context.starts_with("kind-spelter-"));
    assert!(std::env::var_os("KUBECONFIG").is_some());
    context
}

fn kubectl(args: &[&str]) -> String {
    let output = Command::new("kubectl")
        .arg("--context")
        .arg(context())
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "kubectl {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn ownership_drift_dry_run_and_recovery() -> Result<()> {
    let state = MemoryState::new();
    let options = Options::stage("test");
    let ns = format!("config-{}", std::process::id());
    let app = |color: &'static str| {
        let name = ns.clone();
        Stack::new("settings")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let namespace = Namespace::dedicated(&cx, name)?.destroy();
                    namespace.config_map("theme", [("color", color)])?;
                    Ok(())
                }
            })
    };
    let get = || {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "configmap",
            "theme",
            "-o",
            "jsonpath={.data.color}",
        ])
    };
    let first = app("blue");
    first.plan(&options).await?;
    assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    first.deploy(&options).await?;
    assert_eq!(get(), "blue");
    assert!(first.plan(&options).await?.is_noop());
    let next = app("green");
    assert_eq!(
        next.plan(&options).await?.change("theme").unwrap().action,
        Action::Update
    );
    assert_eq!(get(), "blue");
    let (_, updating) = next.save_plan(&options).await?;
    kubectl(&["-n", &ns, "delete", "configmap", "theme"]);
    assert!(
        next.apply_saved(&updating, updating.digest(), false)
            .await
            .is_err()
    );
    assert!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            "configmap",
            "theme",
            "--ignore-not-found",
            "-o",
            "name"
        ])
        .is_empty()
    );
    assert_eq!(
        next.plan(&options).await?.change("theme").unwrap().action,
        Action::Create
    );
    next.deploy(&options).await?;
    assert_eq!(get(), "green");
    kubectl(&[
        "-n",
        &ns,
        "annotate",
        "configmap",
        "theme",
        "controller=test",
    ]);
    assert!(next.plan(&options).await?.is_noop());
    kubectl(&[
        "-n",
        &ns,
        "patch",
        "configmap",
        "theme",
        "--type=merge",
        "--field-manager=someone-else",
        "-p",
        &json!({"data":{"color":"red"}}).to_string(),
    ]);
    assert_eq!(next.drift(&options).await?.exit_code(), 2);
    let error = next.plan(&options).await.unwrap_err().to_string();
    assert!(
        error.contains("conflict") && error.contains("someone-else"),
        "{error}"
    );
    assert!(next.deploy(&options).await.is_err());
    assert_eq!(get(), "red");
    kubectl(&["-n", &ns, "delete", "configmap", "theme"]);
    assert_eq!(next.drift(&options).await?.exit_code(), 2);
    let (plan, saved) = next.save_plan(&options).await?;
    assert_eq!(plan.change("theme").unwrap().action, Action::Create);
    next.apply_saved(&saved, saved.digest(), false).await?;
    assert_eq!(get(), "green");
    assert_eq!(next.drift(&options).await?.exit_code(), 0);
    next.destroy(&options).await?;
    assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn workloads_roll_out_wait_for_jobs_and_restrict_access() -> Result<()> {
    use spelter_kubernetes::{CronJob, Deployment, Job};
    const ALPINE: &str = "docker.io/library/alpine:3.23";
    let state = MemoryState::new();
    let options = Options::stage("test");
    let ns = format!("workloads-{}", std::process::id());
    let app = |rev: &'static str| {
        let name = ns.clone();
        Stack::new("web")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let namespace = Namespace::dedicated(&cx, name)?.destroy();
                    let settings = namespace.config_map("settings", [("revision", rev)])?;
                    let migration =
                        namespace.add(Job::new("migrate").image(ALPINE).command(["echo", rev]));
                    let web = namespace.add(
                        Deployment::new("web")
                            .image(ALPINE)
                            .after(&migration)
                            .port(8080)
                            .replicas(2)
                            .cpu_millis(10)
                            .memory_mib(24)
                            .env("REVISION", rev)
                            .command(["sh", "-c", "while :; do nc -l -p 8080 </dev/null; done"]),
                    );
                    namespace.ingress("public", "test", "web.example.org", &web)?;
                    namespace.add(
                        CronJob::new("housekeeping", "0 1 * * *")
                            .image(ALPINE)
                            .read_config_map("settings")
                            .after(&settings)
                            .command(["echo", "done"]),
                    );
                    Ok(())
                }
            })
    };
    let first = app("one");
    first.deploy(&options).await?;
    assert!(first.plan(&options).await?.is_noop());
    assert_eq!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            "deployment",
            "web",
            "-o",
            "jsonpath={.status.availableReplicas}"
        ]),
        "2"
    );
    assert_eq!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            "deployment",
            "web",
            "-o",
            "jsonpath={.spec.template.spec.automountServiceAccountToken}"
        ]),
        "false"
    );
    assert_eq!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            "role",
            "housekeeping",
            "-o",
            "jsonpath={.rules[0].resourceNames}"
        ]),
        r#"["settings"]"#
    );
    let next = app("two");
    let plan = next.plan(&options).await?;
    assert_eq!(plan.change("migrate").unwrap().action, Action::Replace);
    next.deploy(&options).await?;
    assert_eq!(
        kubectl(&["-n", &ns, "get", "jobs", "-o", "name"])
            .lines()
            .count(),
        1
    );
    assert_eq!(next.drift(&options).await?.exit_code(), 0);
    assert!(next.plan(&options).await?.is_noop());
    next.destroy(&options).await?;
    assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn chart_and_custom_resource_install_together() -> Result<()> {
    use spelter_kubernetes::{Bundle, Chart};
    use std::fs;
    let options = Options::stage("test");
    let ns = format!("chart-{}", std::process::id());
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("templates"))?;
    fs::write(
        dir.path().join("Chart.yaml"),
        "apiVersion: v2\nname: theme\nversion: 0.1.0\n",
    )?;
    fs::write(
        dir.path().join("templates/config.yaml"),
        r#"
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ .Release.Name }}
data:
  color: {{ .Values.color }}
"#,
    )?;
    let path = dir.path().to_owned();
    let group = format!("{ns}.example.org");
    let definitions = [
        json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
            "metadata":{"name":format!("badges.{group}")},
            "spec":{"group":group,"scope":"Namespaced","names":{"kind":"Badge","plural":"badges","singular":"badge"},
                "versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":{"type":"object","properties":{
                "spec":{"type":"object","properties":{"label":{"type":"string"}}}}}}}]}}),
        json!({"apiVersion":format!("{group}/v1"),"kind":"Badge","metadata":{"name":"first"},"spec":{"label":"ready"}}),
    ];
    let name = ns.clone();
    let state = MemoryState::new();
    let app = |reverse: bool| {
        let path = path.clone();
        let name = name.clone();
        let mut objects = definitions.clone();
        if reverse {
            objects.reverse();
        }
        Stack::new("chart")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let path = path.clone();
                let name = name.clone();
                let objects = objects.clone();
                async move {
                    let namespace = Namespace::dedicated(&cx, name)?.destroy();
                    namespace.chart(Chart::local("theme", path).values(json!({"color":"blue"})))?;
                    namespace.install(Bundle::new("badges", objects)?.allow_cluster_objects())?;
                    Ok(())
                }
            })
    };
    let first = app(true);
    first.plan(&options).await?;
    first.deploy(&options).await?;
    assert_eq!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            "cm",
            "theme",
            "-o",
            "jsonpath={.data.color}"
        ]),
        "blue"
    );
    assert_eq!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            &format!("badges.{group}"),
            "first",
            "-o",
            "jsonpath={.spec.label}"
        ]),
        "ready"
    );
    assert!(app(false).plan(&options).await?.is_noop());
    // Removing a CRD deletes every custom resource of its kind, anyone's,
    // so a destroyed stage leaves it in place.
    let plan = first.plan_destroy(&options).await?;
    let crd = plan
        .changes
        .iter()
        .find(|change| {
            change
                .target
                .as_deref()
                .is_some_and(|t| t.contains("CustomResourceDefinition"))
        })
        .unwrap();
    assert_eq!(crd.action, Action::Forget, "{}", plan.render(false));
    first.destroy(&options).await?;
    let crd = format!("badges.{group}");
    assert!(!kubectl(&["get", "crd", &crd, "--ignore-not-found"]).is_empty());
    kubectl(&["delete", "crd", &crd]);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn rust_binary_delivered_by_digest() -> Result<()> {
    let opts = Options::stage("test");
    let ns = format!("rust-{}", std::process::id());
    let name = ns.clone();
    let app = Stack::new("rust")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let namespace = Namespace::dedicated(&cx, name)?.destroy();
                namespace.add(kubernetes_fixture::Hello);
                Ok(())
            }
        });
    let plan = app.plan(&opts).await?;
    let delivery = plan.change("kubernetes-fixture-image").unwrap();
    assert_eq!(delivery.action, Action::Create);
    assert_eq!(delivery.on_removal, Some(spelter::OnRemoval::Retain));
    app.deploy(&opts).await?;
    assert!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            "pods",
            "-o",
            "jsonpath={.items[0].spec.containers[0].image}"
        ])
        .contains("@sha256:")
    );
    // The image is this package's program, which found the job by its ID.
    let logs = kubectl(&["-n", &ns, "logs", "-l", "app.kubernetes.io/name=hello"]);
    assert!(logs.contains("hello from the image"), "{logs}");
    assert_eq!(app.drift(&opts).await?.exit_code(), 0);
    assert!(app.plan(&opts).await?.is_noop());
    app.destroy(&opts).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn missing_generated_credentials_require_explicit_rotation() -> Result<()> {
    let state = MemoryState::new();
    let options = Options::stage("preview");
    let ns = format!("keys-{}", std::process::id());
    let app = |id: &'static str| {
        let ns = ns.clone();
        Stack::new("auth")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let ns = ns.clone();
                async move {
                    Namespace::dedicated(&cx, ns)?
                        .destroy()
                        .random_secret(id, &["token"])?;
                    Ok(())
                }
            })
    };
    let first = app("account");
    first.deploy(&options).await?;
    let (_, review) = first.save_plan(&options).await?;
    kubectl(&["-n", &ns, "delete", "secret", "account"]);
    assert_eq!(first.drift(&options).await?.exit_code(), 2);
    for failure in [
        first.repair(&options).await.unwrap_err(),
        first.plan(&options).await.unwrap_err(),
        first.deploy(&options).await.unwrap_err(),
        first
            .apply_saved(&review, review.digest(), false)
            .await
            .unwrap_err(),
    ] {
        assert!(failure.to_string().contains("rotate"), "{failure}");
    }
    assert!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            "secret",
            "account",
            "--ignore-not-found",
            "-o",
            "name"
        ])
        .is_empty()
    );
    let next = app("replacement");
    next.deploy(&options).await?;
    assert_eq!(next.drift(&options).await?.exit_code(), 0);
    next.destroy(&options).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_copied_annotation_does_not_authorize_changes_to_a_new_uid() -> Result<()> {
    let state = MemoryState::new();
    let options = Options::stage("test");
    let ns = format!("recreated-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let app = |color: Option<&'static str>| {
        let name = ns.clone();
        Stack::new("recreated")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    if let Some(color) = color {
                        Namespace::existing(&cx, name).config_map("theme", [("color", color)])?;
                    }
                    Ok(())
                }
            })
    };
    let cm = |field: &str| {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "cm",
            "theme",
            "-o",
            &format!("jsonpath={{{field}}}"),
        ])
    };
    let original = app(Some("blue"));
    original.deploy(&options).await?;
    let update = app(Some("green"));
    let remove = app(None);
    let (_, change) = update.save_plan(&options).await?;
    let (_, deletion) = remove.save_plan(&options).await?;
    let owner = cm(r".metadata.annotations.spelter\.run/owner");
    assert!(!owner.is_empty());
    let uid = cm(".metadata.uid");
    kubectl(&["-n", &ns, "delete", "cm", "theme"]);
    kubectl(&[
        "-n",
        &ns,
        "create",
        "cm",
        "theme",
        "--from-literal=color=foreign",
    ]);
    kubectl(&[
        "-n",
        &ns,
        "annotate",
        "cm",
        "theme",
        &format!("spelter.run/owner={owner}"),
    ]);
    assert_ne!(cm(".metadata.uid"), uid);
    assert!(
        update
            .apply_saved(&change, change.digest(), false)
            .await
            .is_err()
    );
    assert!(
        remove
            .apply_saved(&deletion, deletion.digest(), false)
            .await
            .is_err()
    );
    assert_eq!(original.drift(&options).await?.exit_code(), 2);
    assert!(original.plan(&options).await.is_err());
    assert!(update.deploy(&options).await.is_err());
    assert!(original.destroy(&options).await.is_err());
    assert_eq!(cm(".data.color"), "foreign");
    kubectl(&["delete", "namespace", &ns]);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_failed_rollout_can_be_corrected_in_place() -> Result<()> {
    use std::time::Duration;
    let state = MemoryState::new();
    let options = Options::stage("test");
    let ns = format!("rollout-{}", std::process::id());
    let app = |broken: bool| {
        let name = ns.clone();
        Stack::new("rollout")
            .provide(Kubernetes::context(context()).timeout(Duration::from_secs(60)))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?.destroy();
                    let command = if broken {
                        "exit 2"
                    } else {
                        "trap 'exit 0' TERM; while :; do sleep 0.1; done"
                    };
                    ns.add(
                        spelter_kubernetes::Deployment::new("api")
                            .image("docker.io/library/alpine:3.23")
                            .progress_deadline_seconds(8)
                            .command(["sh", "-c", command]),
                    );
                    Ok(())
                }
            })
    };
    let failed = app(true);
    let Err(error) = failed.deploy(&options).await else {
        panic!("a failed rollout was confirmed")
    };
    // Either report is true. The crash check names the exit as soon as the
    // container has run. On a busy node the pod may not have started within
    // the progress deadline, and then the deadline is the whole story.
    let reason = error.to_string();
    assert!(
        reason.contains("exit code 2") || reason.contains("progress deadline"),
        "{reason}"
    );
    let uid = || {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "deploy",
            "api",
            "-o",
            "jsonpath={.metadata.uid}",
        ])
    };
    let before = uid();
    let repaired = app(false);
    repaired.deploy(&options).await?;
    assert_eq!(uid(), before);
    assert!(repaired.plan(&options).await?.is_noop());
    assert_eq!(repaired.drift(&options).await?.exit_code(), 0);
    repaired.destroy(&options).await?;
    assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn undeclared_credential_routes_are_drift_even_when_owned_fields_match() -> Result<()> {
    use spelter_kubernetes::Deployment;
    let ns = format!("routes-{}", std::process::id());
    let name = ns.clone();
    let options = Options::stage("test");
    // No pod or real credential is needed. Inspect a disabled deployment's
    // template and the result of a real server-side dry run.
    let app = Stack::new("routes")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let namespace = Namespace::dedicated(&cx, name)?.destroy();
                let image = format!("test.invalid/web@sha256:{}", "a".repeat(64));
                namespace.add(Deployment::new("web").image(image).replicas(0));
                Ok(())
            }
        });
    app.deploy(&options).await?;
    let (_, saved) = app.save_plan(&options).await?;
    assert!(saved.effects().is_empty());
    let extra = json!({"spec":{"template":{"spec":{"containers":[{
        "name":"web", "env":[{"name":"EXTRA","valueFrom":{"secretKeyRef":{
            "name":"other","key":"token","optional":true
        }}}]
    }]}}}});
    kubectl(&[
        "-n",
        &ns,
        "patch",
        "deployment",
        "web",
        "--field-manager=controller-fixture",
        "-p",
        &extra.to_string(),
    ]);
    kubectl(&[
        "-n",
        &ns,
        "rollout",
        "status",
        "deployment/web",
        "--timeout=15s",
    ]);
    let drift = app.drift(&options).await?.exit_code();
    let plan = app.plan(&options).await;
    let stale = app.apply_saved(&saved, saved.digest(), false).await;
    let fresh = app.save_plan(&options).await;
    app.destroy(&options).await?;
    assert_eq!(drift, 2, "missed a new Secret reference");
    let err = plan.unwrap_err().to_string();
    // The program declares no environment, which is the same as an empty
    // one: the field named is the list itself.
    assert!(
        err.contains("undeclared") && err.contains("containers.web.env"),
        "{err}"
    );
    assert!(stale.is_err());
    assert!(fresh.is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn access_added_by_other_managers_is_visible_even_outside_declared_fields() -> Result<()> {
    use spelter::Drift;
    use spelter_kubernetes::Deployment;
    let ns = format!("access-{}", std::process::id());
    let name = ns.clone();
    let options = Options::stage("test");
    let app = Stack::new("access")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let namespace = Namespace::dedicated(&cx, name)?.destroy();
                namespace.config_map("theme", [("color", "blue")])?;
                let image = format!("test.invalid/web@sha256:{}", "a".repeat(64));
                namespace.add(
                    Deployment::new("web")
                        .image(image)
                        .read_config_map("theme")
                        .port(8080)
                        .replicas(0),
                );
                Ok(())
            }
        });
    app.deploy(&options).await?;
    let (_, review) = app.save_plan(&options).await?;
    assert!(review.effects().is_empty());
    let patch = |kind: &str, data: serde_json::Value| {
        kubectl(&[
            "-n",
            &ns,
            "patch",
            kind,
            "web",
            "--type=merge",
            "--field-manager=controller-fixture",
            "-p",
            &data.to_string(),
        ]);
    };
    patch(
        "rolebinding",
        json!({"subjects":[
            {"kind":"ServiceAccount","name":"web","namespace":ns},
            {"kind":"ServiceAccount","name":"not-present","namespace":ns}
        ]}),
    );
    patch(
        "service",
        json!({"spec":{"selector":{"additional":"selection"}}}),
    );
    patch(
        "serviceaccount",
        json!({"imagePullSecrets":[{"name":"not-present"}]}),
    );
    patch(
        "deployment",
        json!({"spec":{"template":{"spec":{"securityContext":{"runAsGroup":65532}}}}}),
    );
    kubectl(&[
        "-n",
        &ns,
        "rollout",
        "status",
        "deployment/web",
        "--timeout=15s",
    ]);
    let drift = app.drift(&options).await?;
    let next = app.plan(&options).await;
    let stale = app.apply_saved(&review, review.digest(), false).await;
    app.destroy(&options).await?;
    for id in ["web/RoleBinding", "web/Account", "web", "web/Service"] {
        assert_eq!(
            drift.resources.get(id),
            Some(&Drift::Changed),
            "{id}: {drift:?}"
        );
    }
    assert!(next.is_err());
    assert!(stale.is_err());
    Ok(())
}

const ALPINE: &str = "docker.io/library/alpine:3.23";
const IDLE: &str = "trap 'exit 0' TERM; while :; do sleep 0.1; done";

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..240 {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn replicas_chosen_by_kubectl_or_an_autoscaler_do_not_lock_the_stack() -> Result<()> {
    use spelter_kubernetes::Deployment;
    let state = MemoryState::new();
    let options = Options::stage("test");
    let ns = format!("scale-{}", std::process::id());
    let app = |replicas: Option<u32>, autoscaled: bool| {
        let name = ns.clone();
        Stack::new("scale")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?.destroy();
                    let mut api = Deployment::new("api")
                        .image(ALPINE)
                        .cpu_millis(10)
                        .command(["sh", "-c", IDLE]);
                    if autoscaled {
                        api = api.autoscaled();
                    }
                    if let Some(count) = replicas {
                        api = api.replicas(count);
                    }
                    ns.add(api);
                    Ok(())
                }
            })
    };
    let replicas = || {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "deploy",
            "api",
            "-o",
            "jsonpath={.spec.replicas}",
        ])
    };
    let free = app(None, false);
    free.deploy(&options).await?;
    kubectl(&["-n", &ns, "scale", "deploy/api", "--replicas=2"]);
    kubectl(&[
        "-n",
        &ns,
        "rollout",
        "status",
        "deploy/api",
        "--timeout=60s",
    ]);
    assert!(free.plan(&options).await?.is_noop());
    free.deploy(&options).await?;
    assert_eq!(free.drift(&options).await?.exit_code(), 0);
    assert_eq!(replicas(), "2");

    let autoscaler = json!({
        "apiVersion":"autoscaling/v2","kind":"HorizontalPodAutoscaler",
        "metadata":{"name":"api","namespace":ns},
        "spec":{"scaleTargetRef":{"apiVersion":"apps/v1","kind":"Deployment","name":"api"},
            "minReplicas":3,"maxReplicas":4,
            "metrics":[{"type":"Resource","resource":{"name":"cpu",
                "target":{"type":"Utilization","averageUtilization":80}}}]}
    });
    let file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(&file, &autoscaler)?;
    kubectl(&["create", "-f", file.path().to_str().unwrap()]);
    wait_for("the autoscaler", || replicas() == "3");
    // Readiness is observed, so a scale-up in progress is reported as drift.
    kubectl(&[
        "-n",
        &ns,
        "rollout",
        "status",
        "deploy/api",
        "--timeout=60s",
    ]);
    let scaled = app(None, true);
    let plan = scaled.plan(&options).await?;
    assert!(plan.is_noop(), "{}", plan.render(false));
    scaled.deploy(&options).await?;
    assert_eq!(scaled.drift(&options).await?.exit_code(), 0);
    assert_eq!(replicas(), "3");

    // An explicit count is a request to take the field from the autoscaler.
    let error = app(Some(1), false)
        .plan(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("spec.replicas")
            && error.contains("kube-controller-manager")
            && error.contains("autoscaled"),
        "{error}"
    );
    assert_eq!(replicas(), "3");
    scaled.destroy(&options).await?;
    assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_typed_worker_is_ready_only_once_its_bindings_connect() -> Result<()> {
    use kubernetes_fixture::{Consumer, Idle};
    use std::time::Duration;
    let ns = format!("worker-{}", std::process::id());
    let options = Options::stage("test");
    let app = |broken: bool| {
        let name = ns.clone();
        Stack::new("worker")
            .provide(Kubernetes::context(context()).timeout(Duration::from_secs(90)))
            .state(MemoryState::new())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?.destroy();
                    if broken {
                        ns.existing_service("queue", 6379)?;
                        ns.add(Consumer);
                    } else {
                        ns.add(Idle);
                    }
                    Ok(())
                }
            })
    };
    // The client gives up within sixteen seconds and the process exits. An
    // unready worker never counts as available, so the deploy cannot pass.
    let broken = app(true);
    let Err(error) = broken.deploy(&options).await else {
        panic!("a worker that cannot connect was reported healthy")
    };
    let error = error.to_string();
    assert!(
        error.contains("consumer") && error.contains("queue unreachable"),
        "{error}"
    );
    broken.destroy(&options).await?;

    let steady = app(false);
    steady.deploy(&options).await?;
    let probe = kubectl(&[
        "-n",
        &ns,
        "get",
        "deploy",
        "idle",
        "-o",
        "jsonpath={.spec.template.spec.containers[0].readinessProbe.exec.command}",
    ]);
    assert!(probe.contains("--spelter-ready"), "{probe}");
    assert!(steady.plan(&options).await?.is_noop());
    assert_eq!(steady.drift(&options).await?.exit_code(), 0);
    steady.destroy(&options).await?;
    assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_crashing_container_fails_the_rollout_with_its_last_log_lines() -> Result<()> {
    use spelter_kubernetes::Deployment;
    let ns = format!("crash-{}", std::process::id());
    let name = ns.clone();
    let options = Options::stage("test");
    let app = Stack::new("crash")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?.destroy();
                ns.add(
                    // A deadline long enough that a busy machine starts
                    // the pod well inside it: the failure must come from
                    // the crash, long before the deadline.
                    Deployment::new("worker")
                        .image(ALPINE)
                        .progress_deadline_seconds(300)
                        .command([
                            "sh",
                            "-c",
                            "echo booting; echo 'cannot reach the queue' >&2; sleep 1; exit 3",
                        ]),
                );
                Ok(())
            }
        });
    let started = std::time::Instant::now();
    let Err(error) = app.deploy(&options).await else {
        panic!("a crashing worker was reported healthy")
    };
    let error = error.to_string();
    assert!(
        error.contains("exit code 3") && error.contains("cannot reach the queue"),
        "{error}"
    );
    assert!(
        started.elapsed().as_secs() < 150,
        "waited {} seconds of a 300 second deadline for a container that crashed at once",
        started.elapsed().as_secs()
    );
    app.destroy(&options).await?;
    Ok(())
}

/// A Job that fails says why, from its container's last lines, as a
/// Deployment does: an image's own output, and the SDK's message when the
/// stack program fails as a Rust Job's pod starts.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_failed_job_says_why_with_its_last_log_lines() -> Result<()> {
    use spelter_kubernetes::Job;
    let ns = format!("failed-{}", std::process::id());
    let options = Options::stage("test");
    let app = |rust: bool| {
        let name = ns.clone();
        Stack::new("failed")
            .provide(Kubernetes::context(context()))
            .state(MemoryState::new())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    if rust {
                        ns.add(kubernetes_fixture::Faulty);
                    } else {
                        ns.add(Job::new("once").image(ALPINE).command([
                            "sh",
                            "-c",
                            "echo starting; echo 'the input is missing' >&2; exit 3",
                        ]));
                    }
                    Ok(())
                }
            })
    };
    for (rust, expected) in [
        (false, vec!["exit code 3", "the input is missing"]),
        (
            true,
            vec![
                "the stack program failed while the function \"faulty\" was starting",
                "reading /etc/faulty.toml",
            ],
        ),
    ] {
        let failing = app(rust);
        let Err(error) = failing.deploy(&options).await else {
            panic!("a failing Job was reported complete")
        };
        let error = error.to_string();
        assert!(
            error.contains("failed (") && expected.iter().all(|line| error.contains(line)),
            "{error}"
        );
        failing.destroy(&options).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn immutable_changes_plan_a_replacement_and_errors_never_echo_values() -> Result<()> {
    use spelter_kubernetes::{Bundle, Chart};
    use std::fs;
    let ns = format!("immutable-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let chart = tempfile::tempdir()?;
    fs::create_dir(chart.path().join("templates"))?;
    fs::write(
        chart.path().join("Chart.yaml"),
        "apiVersion: v2\nname: migrate\nversion: 0.1.0\n",
    )?;
    fs::write(
        chart.path().join("templates/job.yaml"),
        r#"
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ .Release.Name }}
spec:
  template:
    spec:
      restartPolicy: Never
      containers:
      - name: run
        image: docker.io/library/alpine:3.23
        command: ["echo", "{{ .Values.revision }}"]
"#,
    )?;
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |revision: &'static str| {
        let name = ns.clone();
        let chart = chart.path().to_owned();
        Stack::new("immutable")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                let chart = chart.clone();
                async move {
                    let ns = Namespace::existing(&cx, name);
                    let second = revision == "two";
                    ns.apply(
                        "once",
                        json!({"apiVersion":"batch/v1","kind":"Job","metadata":{"name":"once"},
                            "spec":{"template":{"spec":{"restartPolicy":"Never","containers":[{
                                "name":"run","image":ALPINE,"command":["echo",revision],
                                "env":[{"name":"TOKEN","value":format!("plain-env-{revision}")}]
                            }]}}}}),
                    )?;
                    let mut service = json!({"apiVersion":"v1","kind":"Service",
                        "metadata":{"name":"lookup"},
                        "spec":{"selector":{"app":"lookup"},"ports":[{"port":80}]}});
                    if second {
                        service["spec"]["clusterIP"] = json!("None");
                    }
                    ns.apply("lookup", service)?;
                    let labels = json!({"app":"pinned","revision":revision});
                    ns.apply(
                        "pinned",
                        json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"pinned"},
                            "spec":{"replicas":0,"selector":{"matchLabels":labels},
                                "template":{"metadata":{"labels":labels},"spec":{"containers":[
                                    {"name":"run","image":ALPINE}]}}}}),
                    )?;
                    ns.install(Bundle::new(
                        "frozen",
                        [json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"frozen"},
                            "immutable":true,"data":{"revision":revision}})],
                    )?)?;
                    ns.chart(Chart::local("migrate", chart).values(json!({"revision":revision})))?;
                    let role = if second { "edit" } else { "view" };
                    ns.apply(
                        "reader",
                        json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding",
                            "metadata":{"name":"reader"},
                            "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":role},
                            "subjects":[{"kind":"ServiceAccount","name":"default"}]}),
                    )?;
                    Ok(())
                }
            })
    };
    let uid = |kind: &str, name: &str| {
        kubectl(&[
            "-n",
            &ns,
            "get",
            kind,
            name,
            "-o",
            "jsonpath={.metadata.uid}",
        ])
    };
    let objects = [
        ("job", "once"),
        ("service", "lookup"),
        ("deployment", "pinned"),
        ("configmap", "frozen"),
        ("job", "migrate"),
        ("rolebinding", "reader"),
    ];
    app("one").deploy(&options).await?;
    let before = objects.map(|(kind, name)| uid(kind, name));
    let next = app("two");
    let plan = next.plan(&options).await?;
    let replaced = plan
        .changes
        .iter()
        .filter(|c| c.action == Action::Replace)
        .map(|c| c.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(replaced.len(), 6, "{}", plan.render(false));
    let once = plan.change("once").unwrap();
    assert!(
        once.props
            .iter()
            .any(|p| p.path == "manifest.spec.template.spec.containers[0].command[1]"),
        "{}",
        plan.render(false)
    );
    next.deploy(&options).await?;
    let after = objects.map(|(kind, name)| uid(kind, name));
    for (i, (kind, name)) in objects.iter().enumerate() {
        assert_ne!(before[i], after[i], "{kind} {name} was not replaced");
    }
    assert_eq!(
        kubectl(&[
            "-n",
            &ns,
            "get",
            "service",
            "lookup",
            "-o",
            "jsonpath={.spec.clusterIP}"
        ]),
        "None"
    );
    assert_eq!(next.drift(&options).await?.exit_code(), 0);
    assert!(next.plan(&options).await?.is_noop());

    // An invalid template is reported by field. The API server's message
    // repeats the submitted value, which must not reach the user.
    let invalid = {
        let name = ns.clone();
        Stack::new("invalid")
            .provide(Kubernetes::context(context()))
            .state(MemoryState::new())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    Namespace::existing(&cx, name).apply(
                        "bad",
                        json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"bad"},
                            "spec":{"selector":{"matchLabels":{"app":"bad"}},
                                "template":{"metadata":{"labels":{"app":"bad"}},"spec":{"containers":[{
                                    "name":"run","image":ALPINE,
                                    "env":[{"name":"TOKEN","value":"plain-env-marker"}],
                                    "ports":[{"containerPort":70000}]}]}}}}),
                    )?;
                    Ok(())
                }
            })
    };
    let error = invalid.plan(&options).await.unwrap_err().to_string();
    assert!(error.contains("containerPort"), "{error}");
    assert!(
        !error.contains("plain-env-marker") && !error.contains("70000"),
        "{error}"
    );
    next.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn changes_that_would_delete_data_fail_the_plan_and_leave_the_object() -> Result<()> {
    let ns = format!("keep-{}", std::process::id());
    let group = format!("{ns}.spelter.test");
    kubectl(&["create", "namespace", &ns]);
    // An operator's custom resource that may never change a field.
    let definition = json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
        "metadata":{"name":format!("frozens.{group}")},
        "spec":{"group":group,"scope":"Namespaced","names":{"kind":"Frozen","plural":"frozens","singular":"frozen"},
            "versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":{"type":"object","properties":{
            "spec":{"type":"object","properties":{"size":{"type":"string","x-kubernetes-validations":[
                {"rule":"self == oldSelf","message":"field is immutable"}]}}}}}}}]}});
    let file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(&file, &definition)?;
    kubectl(&["create", "-f", file.path().to_str().unwrap()]);
    kubectl(&[
        "wait",
        "--for=condition=Established",
        &format!("crd/frozens.{group}"),
    ]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |changed: Option<&'static str>| {
        let (name, group) = (ns.clone(), group.clone());
        Stack::new("keep")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let (name, group) = (name.clone(), group.clone());
                async move {
                    let ns = Namespace::existing(&cx, name);
                    let class = if changed == Some("data") { "fast" } else { "standard" };
                    ns.apply("data", json!({"apiVersion":"v1","kind":"PersistentVolumeClaim",
                        "metadata":{"name":"data"},"spec":{"storageClassName":class,
                            "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}))?;
                    let size = if changed == Some("db") { "2Mi" } else { "1Mi" };
                    let labels = json!({"app":"db"});
                    ns.apply("db", json!({"apiVersion":"apps/v1","kind":"StatefulSet","metadata":{"name":"db"},
                        "spec":{"replicas":0,"serviceName":"db","selector":{"matchLabels":labels},
                            "template":{"metadata":{"labels":labels},"spec":{"containers":[{"name":"db","image":ALPINE}]}},
                            "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                                "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":size}}}}]}}))?;
                    let size = if changed == Some("frozen") { "large" } else { "small" };
                    ns.apply("frozen", json!({"apiVersion":format!("{group}/v1"),"kind":"Frozen",
                        "metadata":{"name":"frozen"},"spec":{"size":size}}))?;
                    Ok(())
                }
            })
    };
    let uids = || {
        [
            "persistentvolumeclaim/data".to_owned(),
            "statefulset/db".to_owned(),
            format!("frozens.{group}/frozen"),
        ]
        .map(|object| kubectl(&["-n", &ns, "get", &object, "-o", "jsonpath={.metadata.uid}"]))
    };
    let original = app(None);
    original.deploy(&options).await?;
    let before = uids();
    for (id, field) in [("data", "spec"), ("db", "spec"), ("frozen", "spec.size")] {
        let changed = app(Some(id));
        let error = changed.plan(&options).await.unwrap_err().to_string();
        if id == "db" {
            assert!(
                error.contains("cannot change volumeClaimTemplates in place")
                    && error.contains("move the data before removing this one"),
                "{error}"
            );
        } else {
            assert!(
                error.contains(&format!("cannot change {field} in place"))
                    && error.contains("delete it yourself"),
                "{error}"
            );
        }
        assert!(changed.deploy(&options).await.is_err());
        assert_eq!(uids(), before, "{id} was touched");
    }
    assert!(original.plan(&options).await?.is_noop());
    original.destroy(&options).await?;
    kubectl(&["delete", "crd", &format!("frozens.{group}")]);
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// A change Kubernetes refuses in place is named first, even when a new
/// object under the same name would be refused for another reason, here a
/// full quota.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_change_refused_in_place_is_named_before_what_a_new_object_would_meet() -> Result<()> {
    let ns = format!("quota-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    kubectl(&[
        "-n",
        &ns,
        "create",
        "quota",
        "claims",
        "--hard=count/persistentvolumeclaims=1",
    ]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |class: &'static str| {
        let name = ns.clone();
        Stack::new("quota")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    Namespace::existing(&cx, name).apply(
                        "data",
                        json!({"apiVersion":"v1","kind":"PersistentVolumeClaim",
                            "metadata":{"name":"data"},"spec":{"storageClassName":class,
                                "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}),
                    )?;
                    Ok(())
                }
            })
    };
    app("standard").deploy(&options).await?;
    let error = app("fast").plan(&options).await.unwrap_err().to_string();
    let in_place = error.find("cannot change spec in place");
    let quota = error.find("403 Forbidden");
    assert!(
        in_place
            .zip(quota)
            .is_some_and(|(first, then)| first < then),
        "{error}"
    );
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// What cannot be recreated is kept unless the program says otherwise: a
/// claim the program moves to another ID, and on destroy, the namespace
/// with the claims in it, one of which only Kubernetes created, and a
/// definition with a custom resource someone else made of it.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_holds_data_is_retained_when_it_is_moved_or_its_stage_destroyed() -> Result<()> {
    let ns = format!("retain-{}", std::process::id());
    let group = format!("{ns}.spelter.test");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |claim: &'static str| {
        let (name, group) = (ns.clone(), group.clone());
        Stack::new("retain")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let (name, group) = (name.clone(), group.clone());
                async move {
                    let namespace = Namespace::dedicated(&cx, name)?;
                    namespace.apply(claim, json!({"apiVersion":"v1","kind":"PersistentVolumeClaim",
                        "metadata":{"name":claim},"spec":{"accessModes":["ReadWriteOnce"],
                            "resources":{"requests":{"storage":"1Mi"}}}}))?;
                    let labels = json!({"app":"db"});
                    namespace.apply("db", json!({"apiVersion":"apps/v1","kind":"StatefulSet",
                        "metadata":{"name":"db"},
                        "spec":{"replicas":1,"serviceName":"db","selector":{"matchLabels":labels},
                            "template":{"metadata":{"labels":labels},"spec":{"containers":[
                                {"name":"db","image":ALPINE,"command":["sh","-c",IDLE],
                                    "volumeMounts":[{"name":"files","mountPath":"/files"}]}]}},
                            "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                                "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}}))?;
                    let definition = json!({"apiVersion":"apiextensions.k8s.io/v1",
                        "kind":"CustomResourceDefinition","metadata":{"name":format!("notes.{group}")},
                        "spec":{"group":group,"scope":"Namespaced",
                            "names":{"kind":"Note","plural":"notes","singular":"note"},
                            "versions":[{"name":"v1","served":true,"storage":true,"schema":{
                                "openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}});
                    let definitions = spelter_kubernetes::Bundle::new("definitions", [definition])?;
                    namespace.install(definitions.allow_cluster_objects())?;
                    Ok(())
                }
            })
    };
    app("data").deploy(&options).await?;
    let exists = |kind: &str, name: &str| {
        !kubectl(&[
            "-n",
            &ns,
            "get",
            kind,
            name,
            "--ignore-not-found",
            "-o",
            "name",
        ])
        .is_empty()
    };
    wait_for("the StatefulSet's claim", || exists("pvc", "files-db-0"));
    let theirs = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(
        &theirs,
        &json!({"apiVersion":format!("{group}/v1"),"kind":"Note",
        "metadata":{"name":"theirs","namespace":ns}}),
    )?;
    kubectl(&["create", "-f", theirs.path().to_str().unwrap()]);

    // Moving the claim to another ID keeps the old one where it is.
    let moved = app("moved");
    let plan = moved.plan(&options).await?;
    assert_eq!(
        plan.change("data").unwrap().action,
        Action::Forget,
        "{}",
        plan.render(false)
    );
    assert_eq!(plan.change("moved").unwrap().action, Action::Create);
    moved.deploy(&options).await?;
    assert!(exists("pvc", "data") && exists("pvc", "moved"));

    // Destroying the stage keeps all of it.
    let plan = moved.plan_destroy(&options).await?;
    for change in &plan.changes {
        let target = change.target.as_deref().unwrap_or_default();
        let holds = [
            "Namespace",
            "PersistentVolumeClaim",
            "StatefulSet",
            "CustomResourceDefinition",
        ]
        .iter()
        .any(|kind| target.contains(&format!("/{kind}/")));
        assert!(holds, "{}", plan.render(false));
        assert_eq!(change.action, Action::Forget, "{}", plan.render(false));
    }
    moved.destroy(&options).await?;
    assert!(!kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    for (kind, name) in [
        ("pvc", "data"),
        ("pvc", "moved"),
        ("pvc", "files-db-0"),
        ("statefulset", "db"),
        (&format!("notes.{group}"), "theirs"),
    ] {
        assert!(exists(kind, name), "{kind} {name} was deleted");
    }
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    kubectl(&["delete", "crd", &format!("notes.{group}"), "--wait=false"]);
    Ok(())
}

/// A namespace's word is its own: a claim in a namespace that may go with
/// whatever it holds is still kept on removal, so destroying the stage is
/// refused until the claim says `.destroy()` too. Then both go, and the
/// plan says the data goes with the claim.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_namespace_that_may_go_takes_its_claims_and_the_plan_lists_them() -> Result<()> {
    use spelter::RemovalPolicy;
    let ns = format!("letgo-{}", std::process::id());
    let options = Options::stage("test");
    let state = MemoryState::new();
    let app = |claim_word: bool| {
        let name = ns.clone();
        Stack::new("letgo")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let namespace = Namespace::dedicated(&cx, name)?.destroy();
                    let data = claim("data");
                    if claim_word {
                        namespace.apply_with("data", data, RemovalPolicy::Destroy)?;
                    } else {
                        namespace.apply("data", data)?;
                    }
                    Ok(())
                }
            })
    };
    app(false).deploy(&options).await?;
    let error = app(false)
        .plan_destroy(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!(
            "which takes core/PersistentVolumeClaim/{ns}/data with it, and the plan keeps that object as data"
        )),
        "{error}"
    );
    app(true).deploy(&options).await?;
    let volume = bind(&ns, "data");
    let plan = app(true).plan_destroy(&options).await?;
    for id in ["Namespace", "data"] {
        let change = plan.change(id).unwrap();
        assert_eq!(change.action, Action::Delete, "{}", plan.render(false));
    }
    let shown = plan.render(false);
    assert!(
        shown.contains(&format!(
            "this also deletes core/PersistentVolume/-/{volume}, not declared by this stack, and the data in it"
        )),
        "{shown}"
    );
    app(true).destroy(&options).await?;
    assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    Ok(())
}

fn claim(name: &str) -> serde_json::Value {
    json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":name},
        "spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}})
}

/// Bind the claim `name` in `ns` to a volume, as a pod that uses it does,
/// and return the volume's name: a claim nobody has used yet holds no
/// data, and the volume it is bound to does.
fn bind(ns: &str, name: &str) -> String {
    let pod = format!("binder-{name}");
    let overrides = json!({"spec":{"containers":[{"name":"binder","image":ALPINE,
        "command":["true"],"volumeMounts":[{"name":"d","mountPath":"/d"}]}],
        "volumes":[{"name":"d","persistentVolumeClaim":{"claimName":name}}]}});
    kubectl(&[
        "-n",
        ns,
        "run",
        &pod,
        "--image",
        ALPINE,
        "--restart=Never",
        &format!("--overrides={overrides}"),
    ]);
    wait_for("the claim to be bound", || {
        kubectl(&[
            "-n",
            ns,
            "get",
            "pvc",
            name,
            "-o",
            "jsonpath={.status.phase}",
        ]) == "Bound"
    });
    kubectl(&["-n", ns, "delete", "pod", &pod, "--wait=true"]);
    kubectl(&[
        "-n",
        ns,
        "get",
        "pvc",
        name,
        "-o",
        "jsonpath={.spec.volumeName}",
    ])
}

fn uid(ns: &str, object: &str) -> String {
    kubectl(&["-n", ns, "get", object, "-o", "jsonpath={.metadata.uid}"])
}

fn present(ns: &str, object: &str) -> bool {
    !kubectl(&["-n", ns, "get", object, "--ignore-not-found", "-o", "name"]).is_empty()
}

/// An ID names one object. Turning a StatefulSet into a Deployment under
/// its ID, or a Deployment into a StatefulSet, is refused, and the plan says
/// to give the new object its own ID. Then the old object leaves the stack
/// under the policy it was deployed with: the StatefulSet, which holds its
/// claims, is kept, and the Deployment goes. A name change of what can be
/// recreated is still a replacement.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn an_id_names_one_object_and_the_old_one_leaves_by_its_own_policy() -> Result<()> {
    let ns = format!("kinds-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let labels = |app: &str| json!({"app":app});
    let stateful = move |name: &str, replicas: u32| {
        json!({"apiVersion":"apps/v1","kind":"StatefulSet","metadata":{"name":name},
            "spec":{"replicas":replicas,"serviceName":name,"selector":{"matchLabels":labels(name)},
                "template":{"metadata":{"labels":labels(name)},"spec":{"containers":[
                    {"name":"db","image":ALPINE,"command":["sh","-c",IDLE],
                        "volumeMounts":[{"name":"files","mountPath":"/files"}]}]}},
                "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                    "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}})
    };
    let deployment = move |name: &str| {
        json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":name},
            "spec":{"replicas":0,"selector":{"matchLabels":labels(name)},
                "template":{"metadata":{"labels":labels(name)},"spec":{"containers":[
                    {"name":"web","image":ALPINE}]}}}})
    };
    // 1: db is a StatefulSet and web a Deployment. 2: each is turned into
    // the other under its ID. 3: each new object has its own ID.
    let app = |step: u8| {
        let name = ns.clone();
        Stack::new("kinds")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::existing(&cx, name);
                    let (db, web) = if step == 3 {
                        ("db-deployment", "web-store")
                    } else {
                        ("db", "web")
                    };
                    if step == 1 {
                        ns.apply(db, stateful("db", 1))?;
                        ns.apply(web, deployment("web"))?;
                    } else {
                        ns.apply(db, deployment("db"))?;
                        ns.apply(web, stateful("web", 0))?;
                    }
                    let page = if step == 1 { "page" } else { "page-two" };
                    ns.apply(
                        "page",
                        json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":page}}),
                    )?;
                    Ok(())
                }
            })
    };
    app(1).deploy(&options).await?;
    wait_for("the StatefulSet's claim", || present(&ns, "pvc/files-db-0"));
    let before = [uid(&ns, "statefulset/db"), uid(&ns, "deployment/web")];

    let swapped = app(2);
    let error = swapped.plan(&options).await.unwrap_err().to_string();
    for (from, to) in [
        ("apps/StatefulSet", "apps/Deployment"),
        ("apps/Deployment", "apps/StatefulSet"),
    ] {
        assert!(
            error.contains(from) && error.contains(to) && error.contains("different objects"),
            "{error}"
        );
    }
    assert!(error.contains("its own ID"), "{error}");
    assert!(swapped.deploy(&options).await.is_err());
    assert_eq!(
        [uid(&ns, "statefulset/db"), uid(&ns, "deployment/web")],
        before
    );

    let separate = app(3);
    let plan = separate.plan(&options).await?;
    let shown = plan.render(false);
    assert_eq!(plan.change("db").unwrap().action, Action::Forget, "{shown}");
    assert_eq!(
        plan.change("web").unwrap().action,
        Action::Delete,
        "{shown}"
    );
    assert_eq!(
        plan.change("page").unwrap().action,
        Action::Replace,
        "{shown}"
    );
    separate.deploy(&options).await?;
    assert_eq!(uid(&ns, "statefulset/db"), before[0]);
    assert!(present(&ns, "pvc/files-db-0"));
    assert!(!present(&ns, "deployment/web"));
    assert!(present(&ns, "deployment/db") && present(&ns, "statefulset/web"));
    assert!(present(&ns, "configmap/page-two") && !present(&ns, "configmap/page"));
    assert!(separate.plan(&options).await?.is_noop());
    separate.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// What holds data keeps its ID: a claim moved to another namespace, a
/// StatefulSet renamed and a definition given another group are refused
/// under one ID, a chart's renamed claim already has another. Under new
/// IDs the old objects are kept, and going back takes them back with
/// `--adopt`, as they were.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_holds_data_is_kept_under_its_old_id_and_taken_back() -> Result<()> {
    use spelter_kubernetes::{Bundle, Manifest, Object};
    let pid = std::process::id();
    let (first, second) = (format!("table-a-{pid}"), format!("table-b-{pid}"));
    for ns in [&first, &second] {
        kubectl(&["create", "namespace", ns]);
    }
    let group = move |n: u8| format!("g{n}.table-{pid}.spelter.test");
    let definition = move |n: u8| {
        json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
            "metadata":{"name":format!("notes.{}", group(n))},
            "spec":{"group":group(n),"scope":"Namespaced",
                "names":{"kind":"Note","plural":"notes","singular":"note"},
                "versions":[{"name":"v1","served":true,"storage":true,"schema":{
                    "openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}})
    };
    let stateful = |name: &str| {
        json!({"apiVersion":"apps/v1","kind":"StatefulSet","metadata":{"name":name},
            "spec":{"replicas":0,"serviceName":name,"selector":{"matchLabels":{"app":name}},
                "template":{"metadata":{"labels":{"app":name}},"spec":{"containers":[
                    {"name":"db","image":ALPINE}]}},
                "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                    "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}})
    };
    let state = MemoryState::new();
    let options = Options::stage("test");
    let adopting = Options {
        adopt: true,
        ..Options::stage("test")
    };
    // 1: as first deployed. 2: changed under the same IDs. 3: under new IDs.
    let app = |step: u8| {
        let (first, second) = (first.clone(), second.clone());
        Stack::new("table")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let (first, second) = (first.clone(), second.clone());
                async move {
                    let (a, b) = (
                        Namespace::existing(&cx, first),
                        Namespace::existing(&cx, second),
                    );
                    let moved = step > 1;
                    let id =
                        |old: &'static str, new: &'static str| if step == 3 { new } else { old };
                    (if moved { &b } else { &a }).apply(id("data", "data-b"), claim("data"))?;
                    a.apply(
                        id("db", "db-two"),
                        stateful(if moved { "db-two" } else { "db" }),
                    )?;
                    cx.add(Object::new(
                        id("notes", "notes-two"),
                        Manifest::new(definition(if moved { 2 } else { 1 }))?,
                    ));
                    let cache = if moved { "cache-two" } else { "cache" };
                    a.install(Bundle::new("chart", [claim(cache)])?)?;
                    Ok(())
                }
            })
    };
    app(1).deploy(&options).await?;
    let uids = || {
        [
            uid(&first, "pvc/data"),
            uid(&first, "statefulset/db"),
            kubectl(&[
                "get",
                "crd",
                &format!("notes.{}", group(1)),
                "-o",
                "jsonpath={.metadata.uid}",
            ]),
            uid(&first, "pvc/cache"),
        ]
    };
    let before = uids();

    let error = app(2).plan(&options).await.unwrap_err().to_string();
    for key in [
        format!("core/PersistentVolumeClaim/{first}/data"),
        format!("apps/StatefulSet/{first}/db"),
        format!(
            "apiextensions.k8s.io/CustomResourceDefinition/-/notes.{}",
            group(1)
        ),
    ] {
        assert!(error.contains(&key), "{key}: {error}");
    }
    assert!(
        error.contains("different objects") && error.contains("its own ID"),
        "{error}"
    );
    assert!(!error.contains("cache"), "{error}");

    let separate = app(3);
    let plan = separate.plan(&options).await?;
    let shown = plan.render(false);
    for id in ["data", "db", "notes"] {
        assert_eq!(
            plan.change(id).unwrap().action,
            Action::Forget,
            "{id}: {shown}"
        );
    }
    let chart = plan
        .changes
        .iter()
        .find(|c| {
            c.id.starts_with("chart/PersistentVolumeClaim-cache-") && !c.id.contains("cache-two")
        })
        .unwrap();
    assert_eq!(chart.action, Action::Forget, "{shown}");
    separate.deploy(&options).await?;
    assert_eq!(uids(), before);
    assert!(present(&second, "pvc/data") && present(&first, "statefulset/db-two"));
    assert!(present(&first, "pvc/cache-two"));

    let back = app(1);
    let error = back.plan(&options).await.unwrap_err().to_string();
    assert!(
        error.contains("kept by an earlier deploy or destroy"),
        "{error}"
    );
    back.deploy(&adopting).await?;
    assert_eq!(uids(), before);
    assert!(back.plan(&options).await?.is_noop());
    back.destroy(&options).await?;
    for ns in [&first, &second] {
        kubectl(&["delete", "namespace", ns, "--wait=false"]);
    }
    for n in [1, 2] {
        kubectl(&[
            "delete",
            "crd",
            &format!("notes.{}", group(n)),
            "--ignore-not-found",
        ]);
    }
    Ok(())
}

/// A dedicated namespace's name cannot change under its ID, since it
/// takes everything in it. Declared on a scope of its own, the new one has
/// its own IDs, and the old one, which keeps nothing, goes.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_namespace_renamed_is_refused_under_one_id_and_moves_under_another() -> Result<()> {
    let pid = std::process::id();
    let names = [format!("renamed-one-{pid}"), format!("renamed-two-{pid}")];
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |step: usize| {
        let name = names[step.min(1)].clone();
        Stack::new("renamed")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let cx = if step == 2 { cx.scope("next") } else { cx };
                    let ns = Namespace::dedicated(&cx, name)?;
                    ns.config_map("page", [("greeting", "hello")])?;
                    Ok(())
                }
            })
    };
    app(0).deploy(&options).await?;
    let error = app(1).plan(&options).await.unwrap_err().to_string();
    assert!(
        error.contains("different objects") && error.contains("cx.scope("),
        "{error}"
    );
    let moved = app(2);
    let plan = moved.plan(&options).await?;
    let shown = plan.render(false);
    assert_eq!(
        plan.change("Namespace").unwrap().action,
        Action::Delete,
        "{shown}"
    );
    assert_eq!(
        plan.change("next/Namespace").unwrap().action,
        Action::Create,
        "{shown}"
    );
    moved.deploy(&options).await?;
    assert!(kubectl(&["get", "namespace", &names[0], "--ignore-not-found"]).is_empty());
    assert!(!kubectl(&["get", "namespace", &names[1], "--ignore-not-found"]).is_empty());
    let back = app(0);
    back.deploy(&options).await?;
    assert!(kubectl(&["get", "namespace", &names[1], "--ignore-not-found"]).is_empty());
    back.destroy(&options).await?;
    Ok(())
}

/// A stage with nothing to keep goes with its namespace, as Links does,
/// and deploys again as if it had never been there.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_stage_that_keeps_nothing_goes_with_its_namespace_and_deploys_again() -> Result<()> {
    use spelter_kubernetes::Deployment;
    let ns = format!("again-{}", std::process::id());
    let name = ns.clone();
    let options = Options::stage("test");
    let app = Stack::new("again")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?;
                ns.config_map("page", [("greeting", "hello")])?;
                ns.add(
                    Deployment::new("idle")
                        .image(ALPINE)
                        .command(["sh", "-c", IDLE]),
                );
                Ok(())
            }
        });
    for _ in 0..2 {
        app.deploy(&options).await?;
        assert!(app.plan(&options).await?.is_noop());
        let plan = app.plan_destroy(&options).await?;
        for change in &plan.changes {
            assert_eq!(change.action, Action::Delete, "{}", plan.render(false));
        }
        app.destroy(&options).await?;
        assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    }
    Ok(())
}

/// A stage with a claim keeps the claim and its namespace when it is
/// destroyed. Deploying it again is refused until the deploy says
/// `--adopt`, which takes both back with the data on the claim.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_kept_stage_is_taken_back_with_adopt_and_its_data() -> Result<()> {
    let ns = format!("back-{}", std::process::id());
    let name = ns.clone();
    let options = Options::stage("test");
    let adopting = Options {
        adopt: true,
        ..Options::stage("test")
    };
    let app = Stack::new("back")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?;
                ns.apply("data", claim("data"))?;
                let labels = json!({"app":"app"});
                ns.apply("app", json!({"apiVersion":"apps/v1","kind":"Deployment",
                    "metadata":{"name":"app"},
                    "spec":{"selector":{"matchLabels":labels},"strategy":{"type":"Recreate"},
                        "template":{"metadata":{"labels":labels},"spec":{
                            "containers":[{"name":"app","image":ALPINE,"command":["sh","-c",IDLE],
                                "volumeMounts":[{"name":"data","mountPath":"/data"}]}],
                            "volumes":[{"name":"data","persistentVolumeClaim":{"claimName":"data"}}]}}}}))?;
                Ok(())
            }
        });
    let running = || {
        wait_for("one running pod", || {
            kubectl(&[
                "-n",
                &ns,
                "get",
                "pods",
                "--field-selector=status.phase=Running",
                "-o",
                "name",
            ])
            .lines()
            .count()
                == 1
        })
    };
    app.deploy(&options).await?;
    running();
    kubectl(&[
        "-n",
        &ns,
        "exec",
        "deploy/app",
        "--",
        "sh",
        "-c",
        "echo kept > /data/marker",
    ]);
    let before = [
        kubectl(&["get", "namespace", &ns, "-o", "jsonpath={.metadata.uid}"]),
        uid(&ns, "pvc/data"),
    ];

    let plan = app.plan_destroy(&options).await?;
    let shown = plan.render(false);
    assert_eq!(
        plan.change("Namespace").unwrap().action,
        Action::Forget,
        "{shown}"
    );
    assert_eq!(
        plan.change("data").unwrap().action,
        Action::Forget,
        "{shown}"
    );
    assert_eq!(
        plan.change("app").unwrap().action,
        Action::Delete,
        "{shown}"
    );
    app.destroy(&options).await?;
    assert!(present(&ns, "pvc/data") && !present(&ns, "deployment/app"));

    let error = app.plan(&options).await.unwrap_err().to_string();
    assert!(
        error.contains("kept by an earlier deploy or destroy of this stack and stage")
            && error.contains("--adopt"),
        "{error}"
    );
    assert!(app.deploy(&options).await.is_err());
    app.deploy(&adopting).await?;
    let after = [
        kubectl(&["get", "namespace", &ns, "-o", "jsonpath={.metadata.uid}"]),
        uid(&ns, "pvc/data"),
    ];
    assert_eq!(after, before);
    running();
    let marker = kubectl(&["-n", &ns, "exec", "deploy/app", "--", "cat", "/data/marker"]);
    assert_eq!(marker.trim(), "kept");
    assert!(app.plan(&options).await?.is_noop());
    app.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// A claim cannot change its name under one ID: the program gives the new
/// claim its own ID and the old one is kept. Going back to the old ID finds
/// the kept claim, which `--adopt` takes back as it was.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_claim_renamed_and_renamed_back_is_taken_back_with_adopt() -> Result<()> {
    let ns = format!("rename-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let adopting = Options {
        adopt: true,
        ..Options::stage("test")
    };
    let app = |id: &'static str, name: &'static str| {
        let namespace = ns.clone();
        Stack::new("rename")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let namespace = namespace.clone();
                async move {
                    Namespace::existing(&cx, namespace).apply(id, claim(name))?;
                    Ok(())
                }
            })
    };
    app("data", "data").deploy(&options).await?;
    let original = uid(&ns, "pvc/data");

    let error = app("data", "moved")
        .plan(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("different objects") && error.contains("its own ID"),
        "{error}"
    );

    let moved = app("moved", "moved");
    let plan = moved.plan(&options).await?;
    assert_eq!(plan.change("data").unwrap().action, Action::Forget);
    assert_eq!(plan.change("moved").unwrap().action, Action::Create);
    moved.deploy(&options).await?;
    assert!(present(&ns, "pvc/data") && present(&ns, "pvc/moved"));

    let back = app("data", "data");
    let error = back.plan(&options).await.unwrap_err().to_string();
    assert!(
        error.contains("kept by an earlier deploy or destroy of this stack and stage")
            && error.contains("--adopt"),
        "{error}"
    );
    back.deploy(&adopting).await?;
    assert_eq!(uid(&ns, "pvc/data"), original);
    assert!(present(&ns, "pvc/moved"));
    assert!(back.plan(&options).await?.is_noop());
    back.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// A claim the program lets go says, wherever a plan shows it, that the
/// data in its volume goes with it, on the volume's line: when the program
/// opts out of keeping it, and when it is removed.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_claim_let_go_says_its_data_goes_with_it() -> Result<()> {
    use spelter::RemovalPolicy;
    let ns = format!("letgo-claim-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |id: &'static str, removal: Option<RemovalPolicy>| {
        let namespace = ns.clone();
        Stack::new("optout")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let namespace = namespace.clone();
                async move {
                    let ns = Namespace::existing(&cx, namespace);
                    match removal {
                        Some(removal) => ns.apply_with(id, claim(id), removal)?,
                        None => ns.apply(id, claim(id))?,
                    };
                    Ok(())
                }
            })
    };
    app("data", None).deploy(&options).await?;
    let volume = bind(&ns, "data");
    let lost = format!(
        "deletes core/PersistentVolume/-/{volume}, not declared by this stack, and the data in it"
    );
    let opted = app("data", Some(RemovalPolicy::Destroy));
    let plan = opted.plan(&options).await?;
    let shown = plan.render(false);
    assert_eq!(
        plan.change("data").unwrap().on_removal,
        Some(spelter::OnRemoval::Destroy),
        "{shown}"
    );
    let line = shown.find("deleted on removal").expect(&shown);
    assert!(
        shown[line..].contains(&format!("removing it then also {lost}")),
        "{shown}"
    );
    opted.deploy(&options).await?;

    let moved = app("moved", Some(RemovalPolicy::Destroy));
    let plan = moved.plan(&options).await?;
    let shown = plan.render(false);
    assert_eq!(
        plan.change("data").unwrap().action,
        Action::Delete,
        "{shown}"
    );
    assert!(shown.contains(&format!("this also {lost}")), "{shown}");
    moved.deploy(&options).await?;
    assert!(!present(&ns, "pvc/data") && present(&ns, "pvc/moved"));
    moved.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

fn namespace_uid(ns: &str) -> String {
    kubectl(&["get", "namespace", ns, "-o", "jsonpath={.metadata.uid}"])
}

/// A plan that a namespace's deletion would make a liar of is refused:
/// what the plan keeps, or never named, is in the namespace it deletes.
/// The refusal names the namespace and what is in it, and nothing goes.
async fn refused_and_nothing_goes(app: &spelter::App, ns: &str, objects: &[&str]) -> String {
    let options = Options::stage("test");
    let before: Vec<String> = objects.iter().map(|object| uid(ns, object)).collect();
    let namespace = namespace_uid(ns);
    let error = app.plan_destroy(&options).await.unwrap_err().to_string();
    assert!(app.destroy(&options).await.is_err());
    let after: Vec<String> = objects.iter().map(|object| uid(ns, object)).collect();
    assert_eq!(after, before, "{error}");
    assert_eq!(namespace_uid(ns), namespace, "{error}");
    error
}

/// Finding A, first route: a claim the program stops declaring is kept,
/// and the namespace no longer knows of it. Destroying the stage would
/// take it with the namespace, and its volume with its data: the plan is
/// refused, naming both.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_claim_no_longer_declared_does_not_go_with_its_namespace() -> Result<()> {
    let ns = format!("forgotten-{}", std::process::id());
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |with_claim: bool| {
        let name = ns.clone();
        Stack::new("forgotten")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    ns.config_map("page", [("greeting", "hello")])?;
                    if with_claim {
                        ns.apply("data", claim("data"))?;
                    }
                    Ok(())
                }
            })
    };
    app(true).deploy(&options).await?;
    let without = app(false);
    let plan = without.plan(&options).await?;
    let shown = plan.render(false);
    assert_eq!(
        plan.change("data").unwrap().action,
        Action::Forget,
        "{shown}"
    );
    without.deploy(&options).await?;
    // The claim's data is in the volume it is bound to, which the
    // namespace's deletion would delete with it.
    let volume = bind(&ns, "data");
    let error = refused_and_nothing_goes(&without, &ns, &["pvc/data", "cm/page"]).await;
    for words in [
        "Namespace".to_owned(),
        format!("core/PersistentVolume/-/{volume} (the data in it)"),
        ".destroy()".to_owned(),
        ".retain()".to_owned(),
    ] {
        assert!(error.contains(&words), "{words}: {error}");
    }
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding A, second route: a claim declared through
/// `Namespace::existing` beside the `Namespace::dedicated` of the same
/// name. The dedicated value does not see it, the claim is kept, and the
/// namespace would take it: the plan is refused, naming both.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_claim_declared_through_another_value_does_not_go_with_the_namespace() -> Result<()> {
    let ns = format!("beside-{}", std::process::id());
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |beside: bool| {
        let name = ns.clone();
        Stack::new("beside")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name.clone())?;
                    ns.config_map("page", [("greeting", "hello")])?;
                    if beside {
                        Namespace::existing(&cx, name).apply("data", claim("data"))?;
                    }
                    Ok(())
                }
            })
    };
    // The claim goes in once its namespace exists.
    app(false).deploy(&options).await?;
    let beside = app(true);
    beside.deploy(&options).await?;
    let error = refused_and_nothing_goes(&beside, &ns, &["pvc/data", "cm/page"]).await;
    for words in [
        "Namespace".to_owned(),
        "data".to_owned(),
        format!("core/PersistentVolumeClaim/{ns}/data"),
    ] {
        assert!(error.contains(&words), "{words}: {error}");
    }
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding A, third route: a ConfigMap that a retaining scope adds to the
/// namespace. Its plan line says it is retained, so the namespace's
/// deletion may not take it: the plan is refused, naming both.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_a_retaining_scope_adds_does_not_go_with_the_namespace() -> Result<()> {
    use spelter::RemovalPolicy;
    let ns = format!("scoped-{}", std::process::id());
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |kept: bool| {
        let name = ns.clone();
        Stack::new("scoped")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name.clone())?;
                    ns.config_map("page", [("greeting", "hello")])?;
                    if kept {
                        let keeping = cx.with_removal_policy(RemovalPolicy::Retain);
                        Namespace::existing(&keeping, name).config_map("kept", [("a", "b")])?;
                    }
                    Ok(())
                }
            })
    };
    app(false).deploy(&options).await?;
    let kept = app(true);
    kept.deploy(&options).await?;
    let error = refused_and_nothing_goes(&kept, &ns, &["cm/kept", "cm/page"]).await;
    for words in [
        "Namespace".to_owned(),
        "kept".to_owned(),
        format!("core/ConfigMap/{ns}/kept"),
    ] {
        assert!(error.contains(&words), "{words}: {error}");
    }
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// A StatefulSet's claim is in the namespace and the stack never declared
/// it. Its namespace goes only when declared to with `.destroy()`, and the
/// plan then names the claim in what goes with it.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_stateful_set_claim_goes_with_its_namespace_only_when_it_is_declared_to() -> Result<()> {
    use spelter::RemovalPolicy;
    let ns = format!("claims-{}", std::process::id());
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |destroy: bool| {
        let name = ns.clone();
        Stack::new("claims")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    let ns = if destroy { ns.destroy() } else { ns };
                    let labels = json!({"app":"db"});
                    ns.apply_with("db", json!({"apiVersion":"apps/v1","kind":"StatefulSet",
                        "metadata":{"name":"db"},
                        "spec":{"replicas":1,"serviceName":"db","selector":{"matchLabels":labels},
                            "template":{"metadata":{"labels":labels},"spec":{"containers":[
                                {"name":"db","image":ALPINE,"command":["sh","-c",IDLE],
                                    "volumeMounts":[{"name":"files","mountPath":"/files"}]}]}},
                            "volumeClaimTemplates":[{"metadata":{"name":"files"},"spec":{
                                "accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}}),
                        RemovalPolicy::Destroy)?;
                    Ok(())
                }
            })
    };
    let kept = app(false);
    kept.deploy(&options).await?;
    let bound = || {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "pvc",
            "files-db-0",
            "--ignore-not-found",
            "-o",
            "jsonpath={.spec.volumeName}",
        ])
    };
    wait_for("the StatefulSet's claim to be bound", || {
        !bound().is_empty()
    });
    let address = format!("core/PersistentVolumeClaim/{ns}/files-db-0");
    let volume = format!("core/PersistentVolume/-/{} (the data in it)", bound());
    let error = refused_and_nothing_goes(&kept, &ns, &["pvc/files-db-0", "statefulset/db"]).await;
    for words in [volume.as_str(), "Namespace", ".destroy()", ".retain()"] {
        assert!(error.contains(words), "{words}: {error}");
    }

    let going = app(true);
    going.deploy(&options).await?;
    let plan = going.plan_destroy(&options).await?;
    let shown = plan.render(false);
    let line = shown
        .lines()
        .find(|line| line.contains(&address))
        .unwrap_or_else(|| panic!("{shown}"));
    assert!(line.contains("not declared"), "{shown}");
    going.destroy(&options).await?;
    assert!(kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
    Ok(())
}

/// Finding B: another stack's live object is refused while planning, with
/// `--adopt` and without, before anything is written.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn another_stacks_object_is_refused_while_planning_even_with_adopt() -> Result<()> {
    let ns = format!("theirs-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let adopting = Options {
        adopt: true,
        ..Options::stage("test")
    };
    let options = Options::stage("test");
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
                    ns.apply("data", claim("data"))?;
                    Ok(())
                }
            })
    };
    let owner = stack("adopt", false);
    owner.deploy(&options).await?;
    let data = uid(&ns, "pvc/data");
    let other = stack("other", true);
    for options in [&options, &adopting] {
        let error = other.plan(options).await.unwrap_err().to_string();
        assert!(error.contains("stack adopt, stage test"), "{error}");
        assert!(other.deploy(options).await.is_err());
    }
    assert!(!present(&ns, "cm/side"));
    assert_eq!(uid(&ns, "pvc/data"), data);
    assert!(owner.plan(&options).await?.is_noop());
    owner.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Finding C: an object that another resource of the stage still holds is
/// not called kept by an earlier deploy. A rename that forgot
/// `renamed_from` is told so, and an object with annotations copied by
/// hand is foreign.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_this_stage_still_holds_is_not_called_kept_earlier() -> Result<()> {
    let ns = format!("holds-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let adopting = Options {
        adopt: true,
        ..Options::stage("test")
    };
    let declared = |id: &'static str, copied: bool, former: Option<&'static str>| {
        let namespace = ns.clone();
        Stack::new("holds")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let namespace = namespace.clone();
                async move {
                    let ns = Namespace::existing(&cx, namespace);
                    let claim = ns.apply(id, claim("data"))?;
                    if let Some(former) = former {
                        claim.renamed_from(former);
                    }
                    if copied {
                        ns.config_map("copied", [("a", "b")])?;
                    }
                    Ok(())
                }
            })
    };
    let app = |id, copied| declared(id, copied, None);
    let first = app("data", false);
    first.deploy(&options).await?;
    let data = uid(&ns, "pvc/data");
    for options in [&options, &adopting] {
        let error = app("moved", false)
            .plan(options)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("data") && error.contains("renamed_from(\"data\")"),
            "{error}"
        );
        assert!(!error.contains("kept by an earlier"), "{error}");
    }
    assert_eq!(uid(&ns, "pvc/data"), data);

    // Annotations copied from the claim onto a ConfigMap made by hand.
    let annotation = |key: &str| {
        kubectl(&[
            "-n",
            &ns,
            "get",
            "pvc",
            "data",
            "-o",
            &format!("jsonpath={{.metadata.annotations.spelter\\.run/{key}}}"),
        ])
    };
    let (owner, stack) = (annotation("owner"), annotation("stack"));
    kubectl(&["-n", &ns, "create", "cm", "copied", "--from-literal=a=b"]);
    kubectl(&[
        "-n",
        &ns,
        "annotate",
        "cm",
        "copied",
        &format!("spelter.run/owner={owner}"),
        &format!("spelter.run/stack={stack}"),
    ]);
    let error = app("data", true)
        .plan(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("not created by this stack"), "{error}");
    assert!(!error.contains("kept by an earlier"), "{error}");

    // Said with renamed_from, the move keeps the object as it is.
    let moved = declared("moved", false, Some("data"));
    let plan = moved.plan(&options).await?;
    let shown = plan.render(false);
    let change = plan.change("moved").unwrap();
    assert_eq!(change.renamed_from.as_deref(), Some("data"), "{shown}");
    assert_ne!(change.action, Action::Replace, "{shown}");
    assert!(plan.change("data").is_none(), "{shown}");
    moved.deploy(&options).await?;
    assert_eq!(uid(&ns, "pvc/data"), data);
    assert!(moved.plan(&options).await?.is_noop());
    moved.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_workload_declared_before_its_config_map_still_rolls_out_its_changes() -> Result<()> {
    use spelter_kubernetes::Deployment;
    let ns = format!("order-{}", std::process::id());
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |greeting: &'static str| {
        let name = ns.clone();
        Stack::new("order")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?.destroy();
                    ns.add(
                        Deployment::new("web")
                            .image(ALPINE)
                            .config_key("GREETING", "page", "greeting")
                            .command(["sh", "-c", IDLE]),
                    );
                    ns.config_map("page", [("greeting", greeting)])?;
                    Ok(())
                }
            })
    };
    let greeting = || {
        let pods = kubectl(&[
            "-n",
            &ns,
            "get",
            "pods",
            "-l",
            "app.kubernetes.io/name=web",
            "--field-selector=status.phase=Running",
            "-o",
            "name",
        ]);
        let pods = pods.lines().collect::<Vec<_>>();
        assert_eq!(pods.len(), 1, "{pods:?}");
        kubectl(&["-n", &ns, "exec", pods[0], "--", "printenv", "GREETING"])
    };
    app("hello").deploy(&options).await?;
    assert_eq!(greeting().trim(), "hello");
    let next = app("hi");
    let plan = next.plan(&options).await?;
    assert_eq!(plan.change("page").unwrap().action, Action::Update);
    assert_eq!(
        plan.change("web").unwrap().action,
        Action::Update,
        "{}",
        plan.render(false)
    );
    next.deploy(&options).await?;
    wait_for("the old pod to stop", || {
        kubectl(&["-n", &ns, "get", "pods", "-o", "name"])
            .lines()
            .count()
            == 1
    });
    assert_eq!(greeting().trim(), "hi");
    next.destroy(&options).await?;
    Ok(())
}

spelter_kubernetes::generated_key!(Session, "session", "key");

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn changed_and_rotated_secrets_reach_running_pods() -> Result<()> {
    use spelter_kubernetes::Deployment;
    let ns = format!("rotate-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    kubectl(&[
        "-n",
        &ns,
        "create",
        "secret",
        "generic",
        "api-token",
        "--from-literal=token=first",
    ]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |rotation: Option<u32>| {
        let name = ns.clone();
        Stack::new("rotate")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::existing(&cx, name);
                    ns.add(
                        Deployment::new("web")
                            .image(ALPINE)
                            .secret_key("TOKEN", "api-token", "token")
                            .secret::<Session>("SESSION")
                            .command(["sh", "-c", IDLE]),
                    );
                    if let Some(rotation) = rotation {
                        ns.rotate_secret("session", rotation)?;
                    }
                    Ok(())
                }
            })
    };
    let env = |variable: &str| {
        let pods = kubectl(&[
            "-n",
            &ns,
            "get",
            "pods",
            "-l",
            "app.kubernetes.io/name=web",
            "-o",
            "name",
        ]);
        let pods = pods.lines().collect::<Vec<_>>();
        assert_eq!(pods.len(), 1, "{pods:?}");
        kubectl(&["-n", &ns, "exec", pods[0], "--", "printenv", variable])
            .trim()
            .to_owned()
    };
    let settle = || {
        wait_for("one pod", || {
            kubectl(&["-n", &ns, "get", "pods", "-o", "name"])
                .lines()
                .count()
                == 1
        })
    };
    let first = app(None);
    first.deploy(&options).await?;
    assert_eq!(env("TOKEN"), "first");
    let session = env("SESSION");

    // Another owner updates the borrowed Secret in place.
    kubectl(&[
        "-n",
        &ns,
        "patch",
        "secret",
        "api-token",
        "-p",
        &json!({"stringData":{"token":"second"}}).to_string(),
    ]);
    assert_eq!(first.drift(&options).await?.exit_code(), 2);
    let plan = first.plan(&options).await?;
    assert_eq!(
        plan.change("web").unwrap().action,
        Action::Update,
        "{}",
        plan.render(false)
    );
    first.deploy(&options).await?;
    settle();
    assert_eq!(env("TOKEN"), "second");
    assert_eq!(env("SESSION"), session);
    assert!(first.plan(&options).await?.is_noop());

    // Rotate the generated key without renaming it.
    let rotated = app(Some(1));
    let plan = rotated.plan(&options).await?;
    assert_eq!(plan.change("session").unwrap().action, Action::Replace);
    assert_eq!(plan.change("web").unwrap().action, Action::Update);
    rotated.deploy(&options).await?;
    settle();
    assert_ne!(env("SESSION"), session);
    assert_eq!(env("TOKEN"), "second");
    assert!(rotated.plan(&options).await?.is_noop());
    assert_eq!(rotated.drift(&options).await?.exit_code(), 0);
    rotated.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

const SERVE: &str =
    "trap 'exit 0' TERM; while :; do nc -l -p 8080 </dev/null >/dev/null & wait $!; done";

/// The web workload as a namespace declared it before Spelter labelled its
/// pods, under the same IDs: two rolling pods and a Service that selects
/// them by name alone.
fn unlabelled_web(ns: &str, state: &MemoryState) -> spelter::App {
    let name = ns.to_owned();
    Stack::new("labels")
        .provide(Kubernetes::context(context()))
        .state(state.clone())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let below = Namespace::existing(&cx.scope("web"), name.clone());
                let labels = json!({"app.kubernetes.io/name":"web"});
                below.apply("Account", json!({"apiVersion":"v1","kind":"ServiceAccount",
                    "metadata":{"name":"web"},"automountServiceAccountToken":false}))?;
                let workload = Namespace::existing(&cx, name).apply("web", json!({
                    "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"web"},
                    "spec":{"replicas":2,"strategy":{"type":"RollingUpdate"},"minReadySeconds":3,
                        "progressDeadlineSeconds":120,"selector":{"matchLabels":labels},
                        "template":{"metadata":{"labels":labels},"spec":{
                            "serviceAccountName":"web","automountServiceAccountToken":false,
                            "containers":[{"name":"web","image":ALPINE,
                                "command":["sh","-c",SERVE],
                                "ports":[{"name":"app","containerPort":8080}],
                                "readinessProbe":{"tcpSocket":{"port":"app"},"periodSeconds":2}}]}}}
                }))?;
                let mut service = json!({"apiVersion":"v1","kind":"Service","metadata":{"name":"web"},
                    "spec":{"selector":labels,"ports":[{"name":"app","port":8080,"targetPort":"app"}]}});
                service["metadata"]["namespace"] = json!(below.name());
                cx.scope("web").add(
                    spelter_kubernetes::Object::new("Service", spelter_kubernetes::Manifest::new(service)?)
                        .after([workload.name.clone()]),
                );
                Ok(())
            }
        })
}

/// The same workload as a namespace adds it now, adjusted by `change`.
fn labelled_web(
    ns: &str,
    state: &MemoryState,
    change: fn(spelter_kubernetes::Deployment) -> spelter_kubernetes::Deployment,
) -> spelter::App {
    let name = ns.to_owned();
    Stack::new("labels")
        .provide(Kubernetes::context(context()))
        .state(state.clone())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let web = spelter_kubernetes::Deployment::new("web")
                    .image(ALPINE)
                    .port(8080)
                    .writable_root()
                    .command(["sh", "-c", SERVE]);
                Namespace::existing(&cx, name).add(change(web));
                Ok(())
            }
        })
}

/// The pods behind the web Service's ready endpoints.
fn ready_endpoints(ns: &str) -> Vec<String> {
    kubectl(&[
        "-n",
        ns,
        "get",
        "endpointslices",
        "-l",
        "kubernetes.io/service-name=web",
        "-o",
        "jsonpath={range .items[*].endpoints[?(@.conditions.ready==true)]}{.targetRef.name}{\"\\n\"}{end}",
    ])
    .lines()
    .map(str::to_owned)
    .collect()
}

/// The web pods, apart from an intruder, as (name, labelled by Spelter,
/// being removed).
fn web_pods(ns: &str) -> Vec<(String, bool, bool)> {
    let pods: serde_json::Value = serde_json::from_str(&kubectl(&[
        "-n",
        ns,
        "get",
        "pods",
        "-l",
        "app.kubernetes.io/name=web",
        "-o",
        "json",
    ]))
    .unwrap();
    pods["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pod| {
            let meta = &pod["metadata"];
            (
                meta["name"].as_str().unwrap().to_owned(),
                meta["labels"]["spelter.run/workload"].is_string(),
                !meta["deletionTimestamp"].is_null(),
            )
        })
        .filter(|(name, _, _)| name != "intruder")
        .collect()
}

/// Exactly one generation: `count` labelled pods, nothing else running or
/// stopping, no ReplicaSet without its Deployment, and a stack with nothing
/// left to do.
async fn one_generation(ns: &str, app: &spelter::App, count: usize) -> Result<()> {
    let options = Options::stage("test");
    wait_for("only the new pods and their ReplicaSets", || {
        let pods = web_pods(ns);
        let sets: serde_json::Value =
            serde_json::from_str(&kubectl(&["-n", ns, "get", "replicasets", "-o", "json"]))
                .unwrap();
        pods.len() == count
            && pods
                .iter()
                .all(|(_, labelled, stopping)| *labelled && !stopping)
            && sets["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|set| set["metadata"]["ownerReferences"].is_array())
    });
    assert_eq!(ready_endpoints(ns).len(), count);
    assert!(app.plan(&options).await?.is_noop());
    assert_eq!(app.drift(&options).await?.exit_code(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn spelter_labels_keep_foreign_pods_out_and_upgrade_without_downtime() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    let ns = format!("labels-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    unlabelled_web(&ns, &state).deploy(&options).await?;
    wait_for("two endpoints", || ready_endpoints(&ns).len() == 2);

    // A pod from another release that happens to share the common label.
    kubectl(&[
        "-n",
        &ns,
        "run",
        "intruder",
        "--image",
        ALPINE,
        "--labels=app.kubernetes.io/name=web",
        "--",
        "sh",
        "-c",
        SERVE,
    ]);
    wait_for("the intruder to be served", || {
        ready_endpoints(&ns).iter().any(|pod| pod == "intruder")
    });

    let new = labelled_web(&ns, &state, |web| web.replicas(2));
    let plan = new.plan(&options).await?;
    assert_eq!(
        plan.change("web").unwrap().action,
        Action::Replace,
        "{}",
        plan.render(false)
    );
    // Watch the Service throughout the upgrade, apart from the intruder.
    let watching = Arc::new(AtomicBool::new(true));
    let lowest = Arc::new(AtomicUsize::new(usize::MAX));
    let watcher = {
        let (watching, lowest, ns) = (watching.clone(), lowest.clone(), ns.clone());
        std::thread::spawn(move || {
            while watching.load(Ordering::SeqCst) {
                let count = ready_endpoints(&ns)
                    .iter()
                    .filter(|pod| *pod != "intruder")
                    .count();
                lowest.fetch_min(count, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
    };
    let upgraded = new.deploy(&options).await;
    watching.store(false, Ordering::SeqCst);
    watcher.join().unwrap();
    upgraded?;
    assert!(
        lowest.load(Ordering::SeqCst) >= 1,
        "the Service had no ready endpoint during the upgrade"
    );
    let selector = kubectl(&[
        "-n",
        &ns,
        "get",
        "service",
        "web",
        "-o",
        "jsonpath={.spec.selector}",
    ]);
    assert!(selector.contains("spelter.run/workload"), "{selector}");
    one_generation(&ns, &new, 2).await?;
    assert!(!ready_endpoints(&ns).iter().any(|pod| pod == "intruder"));
    new.destroy(&options).await?;
    assert!(
        kubectl(&["-n", &ns, "get", "replicasets", "-o", "name"]).is_empty(),
        "destroy left a ReplicaSet"
    );
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_recreate_successor_stops_the_old_pods_before_its_own_start() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let ns = format!("handover-recreate-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    unlabelled_web(&ns, &state).deploy(&options).await?;
    wait_for("two endpoints", || ready_endpoints(&ns).len() == 2);
    // Rolling before, recreate() after, in the same deploy that replaces it.
    let new = labelled_web(&ns, &state, |web| web.recreate());
    let watching = Arc::new(AtomicBool::new(true));
    let overlapped = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (watching, overlapped, ns) = (watching.clone(), overlapped.clone(), ns.clone());
        std::thread::spawn(move || {
            while watching.load(Ordering::SeqCst) {
                let pods = web_pods(&ns);
                if pods.iter().any(|(_, labelled, _)| *labelled)
                    && pods.iter().any(|(_, labelled, _)| !labelled)
                {
                    overlapped.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
    };
    let deployed = new.deploy(&options).await;
    watching.store(false, Ordering::SeqCst);
    watcher.join().unwrap();
    deployed?;
    assert!(
        !overlapped.load(Ordering::SeqCst),
        "an old pod ran beside a new one"
    );
    // The count that kubectl or an autoscaler chose is kept, and nobody
    // owns it, so declaring one later does not conflict with Spelter.
    one_generation(&ns, &new, 2).await?;
    let deployment: serde_json::Value = serde_json::from_str(&kubectl(&[
        "-n",
        &ns,
        "get",
        "deployment",
        "web",
        "--show-managed-fields",
        "-o",
        "json",
    ]))?;
    for entry in deployment["metadata"]["managedFields"].as_array().unwrap() {
        assert!(
            entry["fieldsV1"]["f:spec"]["f:replicas"].is_null(),
            "{entry}"
        );
    }
    let counted = labelled_web(&ns, &state, |web| web.recreate().replicas(1));
    counted.deploy(&options).await?;
    one_generation(&ns, &counted, 1).await?;
    counted.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// The web Service, and a rolling Deployment that depends on it, so that a
/// destroy deletes the Deployment while its Service still selects the pods.
/// A rendered chart orders its objects this way.
fn web_behind_its_service(ns: &str, state: &MemoryState, workload: bool) -> spelter::App {
    let name = ns.to_owned();
    Stack::new("labels")
        .provide(Kubernetes::context(context()))
        .state(state.clone())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let web = Namespace::existing(&cx.scope("web"), name);
                let labels = json!({"app.kubernetes.io/name":"web"});
                let service = web.apply("Service", json!({"apiVersion":"v1","kind":"Service",
                    "metadata":{"name":"web"},
                    "spec":{"selector":labels,"ports":[{"name":"app","port":8080,"targetPort":"app"}]}}))?;
                if workload {
                    let mut deployment = json!({
                        "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"web"},
                        "spec":{"replicas":2,"strategy":{"type":"RollingUpdate"},"minReadySeconds":3,
                            "progressDeadlineSeconds":120,"selector":{"matchLabels":labels},
                            "template":{"metadata":{"labels":labels},"spec":{
                                "automountServiceAccountToken":false,
                                "containers":[{"name":"web","image":ALPINE,
                                    "command":["sh","-c",SERVE],
                                    "ports":[{"name":"app","containerPort":8080}],
                                    "readinessProbe":{"tcpSocket":{"port":"app"},"periodSeconds":2}}]}}}
                    });
                    deployment["metadata"]["namespace"] = json!(web.name());
                    cx.add(
                        spelter_kubernetes::Object::new(
                            "web",
                            spelter_kubernetes::Manifest::new(deployment)?,
                        )
                        .after([service.name.clone()]),
                    );
                }
                Ok(())
            }
        })
}

fn web_replica_sets(ns: &str) -> usize {
    let sets: serde_json::Value =
        serde_json::from_str(&kubectl(&["-n", ns, "get", "replicasets", "-o", "json"])).unwrap();
    sets["items"].as_array().unwrap().len()
}

/// Only a replacement keeps the old pods serving. A Deployment that is
/// removed, or whose stage is destroyed, takes its pods with it, even while
/// a Service of its name still selects them.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_removed_deployment_takes_its_pods_while_its_service_still_selects_them() -> Result<()> {
    let ns = format!("handover-removed-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let options = Options::stage("test");

    // Removed from the program. The Service stays.
    let state = MemoryState::new();
    web_behind_its_service(&ns, &state, true)
        .deploy(&options)
        .await?;
    wait_for("two endpoints", || ready_endpoints(&ns).len() == 2);
    let service_only = web_behind_its_service(&ns, &state, false);
    service_only.deploy(&options).await?;
    wait_for("the removed Deployment's pods to go", || {
        web_pods(&ns).is_empty() && web_replica_sets(&ns) == 0
    });
    assert!(service_only.plan(&options).await?.is_noop());
    assert_eq!(service_only.drift(&options).await?.exit_code(), 0);
    service_only.destroy(&options).await?;

    // Destroyed. The Deployment depends on the Service, so it goes first.
    let state = MemoryState::new();
    let both = web_behind_its_service(&ns, &state, true);
    both.deploy(&options).await?;
    wait_for("two endpoints", || ready_endpoints(&ns).len() == 2);
    both.destroy(&options).await?;
    wait_for("the destroyed stack's pods to go", || {
        web_pods(&ns).is_empty() && web_replica_sets(&ns) == 0
    });
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn new_pods_that_never_become_ready_leave_the_old_ones_serving() -> Result<()> {
    let ns = format!("handover-unready-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    unlabelled_web(&ns, &state).deploy(&options).await?;
    wait_for("two endpoints", || ready_endpoints(&ns).len() == 2);
    let old = ready_endpoints(&ns);
    // Runs, never listens, so it never becomes ready.
    let broken = labelled_web(&ns, &state, |web| {
        web.progress_deadline_seconds(12)
            .command(["sh", "-c", IDLE])
    });
    let Err(error) = broken.deploy(&options).await else {
        panic!("a replacement that never became ready was confirmed")
    };
    assert!(error.to_string().contains("progress deadline"), "{error}");
    assert_eq!(ready_endpoints(&ns), old);
    let repaired = labelled_web(&ns, &state, |web| web);
    repaired.deploy(&options).await?;
    one_generation(&ns, &repaired, 2).await?;
    repaired.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_deploy_stopped_after_deleting_the_old_deployment_converges_on_the_next() -> Result<()> {
    let ns = format!("handover-crash-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    unlabelled_web(&ns, &state).deploy(&options).await?;
    wait_for("two endpoints", || ready_endpoints(&ns).len() == 2);
    let old = ready_endpoints(&ns);
    // The test holds the old Deployment with a finalizer of its own, whose
    // controller a plan cannot see: the program says it may go.
    stop_after_the_handover(
        &ns,
        &labelled_web(&ns, &state, spelter::ResourceExt::destroy),
    )
    .await;
    assert_eq!(ready_endpoints(&ns), old, "the old pods stopped serving");
    let next = labelled_web(&ns, &state, |web| web);
    next.deploy(&options).await?;
    one_generation(&ns, &next, 2).await?;
    next.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

/// Stop a deploy of `next` once it has deleted the web Deployment and left
/// its ReplicaSets running without it, as if its process were killed.
async fn stop_after_the_handover(ns: &str, next: &spelter::App) {
    // Hold the old Deployment after its deletion so the deploy can be
    // stopped exactly once its ReplicaSet is left without a controller.
    kubectl(&[
        "-n",
        ns,
        "patch",
        "deployment",
        "web",
        "--type=merge",
        "-p",
        r#"{"metadata":{"finalizers":["spelter.test/hold"]}}"#,
    ]);
    let orphaned = || {
        let deleting = kubectl(&[
            "-n",
            ns,
            "get",
            "deployment",
            "web",
            "-o",
            "jsonpath={.metadata.deletionTimestamp}",
        ]);
        let sets = kubectl(&[
            "-n",
            ns,
            "get",
            "replicasets",
            "-o",
            "jsonpath={.items[*].metadata.ownerReferences}",
        ]);
        !deleting.is_empty() && sets.is_empty()
    };
    let options = Options::stage("test");
    {
        let deploy = next.deploy(&options);
        tokio::pin!(deploy);
        let watch = async {
            while !orphaned() {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        };
        tokio::select! {
            result = &mut deploy => panic!("the deploy finished while held: {result:?}"),
            () = watch => {}
        }
    }
    kubectl(&[
        "-n",
        ns,
        "patch",
        "deployment",
        "web",
        "--type=json",
        "-p",
        r#"[{"op":"remove","path":"/metadata/finalizers"}]"#,
    ]);
    wait_for("the old Deployment to go", || {
        kubectl(&["-n", ns, "get", "deployments", "-o", "name"]).is_empty()
    });
}

/// What one stack's replaced Deployment left running belongs to that
/// stack. Another stack's Deployment of the same name, created and
/// destroyed in the same namespace meanwhile, leaves it alone.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn left_behind_replica_sets_are_released_only_by_their_own_stack() -> Result<()> {
    let ns = format!("handover-foreign-{}", std::process::id());
    kubectl(&["create", "namespace", &ns]);
    let state = MemoryState::new();
    let options = Options::stage("test");
    unlabelled_web(&ns, &state).deploy(&options).await?;
    wait_for("two endpoints", || ready_endpoints(&ns).len() == 2);
    let old = ready_endpoints(&ns);
    // The test holds the old Deployment with a finalizer of its own, whose
    // controller a plan cannot see: the program says it may go.
    stop_after_the_handover(
        &ns,
        &labelled_web(&ns, &state, spelter::ResourceExt::destroy),
    )
    .await;
    assert_eq!(ready_endpoints(&ns), old, "the old pods stopped serving");

    // Another stack takes the free name with a Deployment of its own.
    let name = ns.clone();
    let other = Stack::new("other")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let labels = json!({"app":"other"});
                Namespace::existing(&cx, name).apply(
                    "web",
                    json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"web"},
                        "spec":{"replicas":1,"selector":{"matchLabels":labels},
                            "template":{"metadata":{"labels":labels},"spec":{"containers":[
                                {"name":"web","image":ALPINE,"command":["sh","-c",IDLE]}]}}}}),
                )?;
                Ok(())
            }
        });
    other.deploy(&options).await?;
    assert_eq!(ready_endpoints(&ns), old, "another stack released them");
    other.destroy(&options).await?;
    assert_eq!(
        ready_endpoints(&ns),
        old,
        "another stack's destroy released them"
    );

    // Their own stack releases them on its next deploy.
    let next = labelled_web(&ns, &state, |web| web);
    next.deploy(&options).await?;
    one_generation(&ns, &next, 2).await?;
    next.destroy(&options).await?;
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_rust_image_has_system_roots_and_a_writable_tmp() -> Result<()> {
    let ns = format!("image-{}", std::process::id());
    // Supply the cluster's CA as an extra system root. The API server's
    // certificate is not signed by a public authority.
    let authority = kubectl(&[
        "-n",
        "default",
        "get",
        "configmap",
        "kube-root-ca.crt",
        "-o",
        r"jsonpath={.data.ca\.crt}",
    ]);
    let roots = tempfile::NamedTempFile::new()?;
    std::fs::write(roots.path(), authority)?;
    let roots = roots.path().to_owned();
    let name = ns.clone();
    let options = Options::stage("test");
    let app = Stack::new("image")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let (name, roots) = (name.clone(), roots.clone());
            async move {
                let ns = Namespace::dedicated(&cx, name)?.destroy();
                // The fixture's own program declares this job without the
                // extra root, which the pod does not need to find it.
                let image = kubernetes_fixture::image().ca_certificates(roots);
                ns.add(
                    spelter_kubernetes::Job::new("probe")
                        .handler(kubernetes_fixture::probe)
                        .build(image),
                );
                Ok(())
            }
        });
    let deployed = app.deploy(&options).await;
    let logs = kubectl(&[
        "-n",
        &ns,
        "logs",
        "-l",
        "app.kubernetes.io/name=probe",
        "--tail=20",
    ]);
    let root = kubectl(&[
        "-n",
        &ns,
        "get",
        "jobs",
        "-o",
        "jsonpath={.items[0].spec.template.spec.containers[0].securityContext.readOnlyRootFilesystem}",
    ]);
    app.destroy(&options).await?;
    deployed?;
    assert!(logs.contains("wrote /tmp/spelter-probe"), "{logs}");
    assert!(
        logs.contains("verified https://kubernetes.default.svc"),
        "{logs}"
    );
    assert_eq!(root, "true");
    Ok(())
}

// Use the same public fixture as an external provider. Inspect the live
// objects independently through kubectl, including the superseded name.
mod conformance {
    use super::*;
    use spelter::testing::{ProviderFixture, Revision, check_approvals, check_provider};
    use spelter_kubernetes::{Manifest, Object};

    #[derive(Clone)]
    struct Colors(String);

    fn expected(revision: Revision) -> (&'static str, &'static str) {
        match revision {
            Revision::Initial => ("theme", "blue"),
            Revision::Updated => ("theme", "green"),
            Revision::Replaced => ("palette", "purple"),
        }
    }

    impl ProviderFixture for Colors {
        type Resource = Object;

        fn provider(&self) -> Kubernetes {
            Kubernetes::context(context())
        }

        fn resource(&self, revision: Revision) -> Object {
            let (name, color) = expected(revision);
            let manifest = Manifest::new(json!({
                "apiVersion":"v1", "kind":"ConfigMap",
                "metadata":{"namespace": self.0,"name":name},
                "data":{"color":color}
            }))
            .unwrap();
            Object::new("Colors", manifest)
        }

        fn consumer(&self, cx: &spelter::Scope, colors: &spelter::Handle<Object>) -> Result<()> {
            let view = Manifest::new(json!({
                "apiVersion":"v1","kind":"ConfigMap",
                "metadata":{"namespace":self.0,"name":"view"},
                "data":{"source":""}
            }))?;
            let config =
                spelter::Input::from(view).with_output(&["data", "source"], &colors.name)?;
            cx.add(Object::new("View", config));
            Ok(())
        }

        async fn check(&self, revision: Option<Revision>) -> Result<()> {
            let wanted = revision.map(expected);
            for name in ["theme", "palette", "view"] {
                let current = kubectl(&[
                    "-n",
                    &self.0,
                    "get",
                    "configmap",
                    name,
                    "--ignore-not-found",
                    "-o",
                    "json",
                ]);
                if let Some((_, color)) = wanted.filter(|(target, _)| *target == name) {
                    let object: serde_json::Value = serde_json::from_str(&current)?;
                    assert_eq!(object["data"], json!({ "color": color }));
                    assert!(object["metadata"]["annotations"]["spelter.run/owner"].is_string());
                } else {
                    assert!(current.is_empty(), "unexpected ConfigMap {name}");
                }
            }
            Ok(())
        }

        async fn drift(&self) -> Result<()> {
            // Dropping a field leaves it free for repair. Another manager
            // claiming the field is a separate, deliberately failing test.
            kubectl(&[
                "-n",
                &self.0,
                "patch",
                "configmap",
                "palette",
                "--type=json",
                "-p",
                r#"[{"op":"remove","path":"/data/color"}]"#,
            ]);
            Ok(())
        }

        async fn remove(&self, revision: Revision) -> Result<()> {
            kubectl(&["-n", &self.0, "delete", "configmap", expected(revision).0]);
            Ok(())
        }

        async fn create_foreign(&self) -> Result<()> {
            kubectl(&[
                "-n",
                &self.0,
                "create",
                "configmap",
                "theme",
                "--from-literal=color=foreign",
            ]);
            Ok(())
        }

        async fn check_foreign_and_remove(&self) -> Result<()> {
            let object: serde_json::Value = serde_json::from_str(&kubectl(&[
                "-n",
                &self.0,
                "get",
                "configmap",
                "theme",
                "-o",
                "json",
            ]))?;
            assert_eq!(object["data"], json!({"color":"foreign"}));
            assert!(object["metadata"]["annotations"]["spelter.run/owner"].is_null());
            self.remove(Revision::Initial).await
        }
    }

    #[tokio::test]
    #[ignore = "scripts/check kubernetes"]
    async fn config_maps_pass_the_public_provider_suite() -> Result<()> {
        let ns = format!("fixture-{}", std::process::id());
        kubectl(&["create", "namespace", &ns]);
        let result = async {
            let fixture = Colors(ns.clone());
            check_provider(fixture.clone()).await?;
            check_approvals(fixture).await
        }
        .await;
        kubectl(&["delete", "namespace", &ns]);
        result
    }
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn admission_cannot_substitute_an_image_in_a_reviewed_deployment() -> Result<()> {
    let other = format!("test.invalid/other@sha256:{}", "b".repeat(64));
    admission_substitution(
        "containers.web.image",
        "deployments",
        format!(r#"[JSONPatch{{op:"replace",path:"/spec/template/spec/containers/0/image",value:"{other}"}}]"#),
        ".spec.template.spec.containers[0].image",
        &other,
    ).await
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn admission_cannot_add_a_lifecycle_command_to_a_reviewed_deployment() -> Result<()> {
    admission_substitution(
        "containers.web.lifecycle",
        "deployments",
        r#"[JSONPatch{op:"add",path:"/spec/template/spec/containers/0/lifecycle",value:{"postStart":{"exec":{"command":["unexpected-command"]}}}}]"#.into(),
        ".spec.template.spec.containers[0].lifecycle.postStart.exec.command[0]",
        "unexpected-command",
    ).await
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn admission_cannot_rewrite_the_approved_config_map() -> Result<()> {
    admission_substitution(
        "data.title",
        "configmaps",
        r#"[JSONPatch{op:"replace",path:"/data/title",value:"substituted-title"}]"#.into(),
        ".data.title",
        "substituted-title",
    )
    .await
}

async fn admission_substitution(
    field: &str,
    resource: &str,
    expression: String,
    query: &str,
    other: &str,
) -> Result<()> {
    use spelter_kubernetes::Deployment;
    let ns = format!("admit-{}-{}", field.replace('.', "-"), std::process::id());
    let (group, kind, example) = match resource {
        "configmaps" => ("", "configmap", "--from-literal=title=expected"),
        "deployments" => ("apps", "deployment", "--image=test.invalid/check"),
        _ => unreachable!(),
    };
    kubectl(&["create", "namespace", &ns]);
    let name = ns.clone();
    let options = Options::stage("test");
    let app = Stack::new("admit")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            async move {
                let image = format!("test.invalid/web@sha256:{}", "a".repeat(64));
                let namespace = Namespace::existing(&cx, name);
                namespace.config_map("page", [("title", "expected")])?;
                namespace.add(Deployment::new("web").image(image).replicas(0));
                Ok(())
            }
        });
    let (_, review) = app.save_plan(&options).await?;
    // Change the cluster's admission policy *after* review. Only intercept
    // creates inside this test's own, otherwise empty namespace.
    let policy = format!("{ns}.spelter.test");
    let api = "admissionregistration.k8s.io/v1";
    let rules = json!({"apiVersion":"v1","kind":"List","items":[
        {
            "apiVersion":api,"kind":"MutatingAdmissionPolicy","metadata":{"name":policy},
            "spec":{
                "reinvocationPolicy":"Never",
                "matchConstraints":{
                    "namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":ns}},
                    "resourceRules":[{"apiGroups":[group],"apiVersions":["v1"],
                        "operations":["CREATE"],"resources":[resource]}]
                },
                "mutations":[{"patchType":"JSONPatch","jsonPatch":{"expression":expression}}]
            }
        },
        {"apiVersion":api,"kind":"MutatingAdmissionPolicyBinding",
         "metadata":{"name":policy},"spec":{"policyName":policy}}
    ]});
    let file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(&file, &rules)?;
    let path = file.path().to_str().unwrap();
    kubectl(&["create", "-f", path]);
    // Wait for the apiserver's policy cache independently of Spelter.
    let mut active = false;
    for _ in 0..50 {
        if kubectl(&[
            "-n",
            &ns,
            "create",
            kind,
            "check",
            example,
            "--dry-run=server",
            "-o",
            &format!("jsonpath={{{query}}}"),
        ]) == other
        {
            active = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let fresh = app.save_plan(&options).await;
    let stale = app.apply_saved(&review, review.digest(), false).await;
    let remaining = kubectl(&[
        "-n",
        &ns,
        "get",
        "deployment,serviceaccount,configmap",
        "-o",
        "name",
    ]);
    kubectl(&["delete", "-f", path]);
    kubectl(&["delete", "namespace", &ns, "--wait=false"]);
    assert!(active, "the policy did not run");
    for failure in [fresh.err(), stale.err()] {
        let detail = failure.expect("accepted a changed object").to_string();
        assert!(detail.contains(field), "{detail}");
        assert!(!detail.contains(other));
    }
    assert!(
        !remaining.contains("web") && !remaining.contains("page"),
        "unexpected writes: {remaining}"
    );
    Ok(())
}
