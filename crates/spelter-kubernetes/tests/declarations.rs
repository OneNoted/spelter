//! Offline contracts. These must work with neither a kubeconfig nor state.

use serde_json::{Value, json};
use spelter::{Bindings, Options, Result, Stack};
use spelter_kubernetes::{
    Bundle, Deployment, Kubernetes, Manifest, Namespace, config_key, secret_key, service,
};

service!(Store, "store", 5432);
secret_key!(Writer, "database", "writer");
config_key!(Greeting, "settings", "message");

#[derive(Bindings)]
struct Api {
    store: Store,
    password: Writer,
    message: Greeting,
}

impl spelter::Connector for Api {
    type Client = String;

    async fn open(self) -> Result<Self::Client> {
        assert!(
            std::env::var_os("SPELTER_TEST_POD").is_some(),
            "connected during declaration"
        );
        assert_eq!(self.password.expose(), "test-only");
        assert!(!format!("{:?}", self.password).contains("test-only"));
        Ok(format!(
            "{} at {}",
            self.message.value(),
            self.store.address()
        ))
    }
}

fn app(message: &'static str) -> spelter::App {
    Stack::new("blog")
        .provide_as("west", Kubernetes::context("never-connect"))
        .program(move |cx| async move {
            let ns = Namespace::stage(&cx.with_provider::<Kubernetes>("west"))?;
            ns.random_secret("database", &["reader", "writer"])?;
            ns.config_map("settings", [("message", message)])?;
            ns.deploy(Deployment::service::<Store>("postgres:18"))?;
            let reference = format!("example/api@sha256:{}", "0123456789abcdef".repeat(4));
            ns.deploy(
                Deployment::new("api", reference)
                    .bindings::<spelter::Connected<Api>>()
                    .port(8080),
            )?;
            Ok(())
        })
}

#[tokio::test]
async fn typed_bindings_preserve_origins_and_require_only_named_keys() -> Result<()> {
    let opts = Options::stage("preview_42");
    let app = app("hi");
    let graph = app.graph(&opts).await?;
    let explain = graph.explain("api/Workload", &[])?;
    let fields = |id: &str| {
        explain
            .dependencies
            .iter()
            .find(|e| e.to == id)
            .unwrap()
            .bindings
            .clone()
    };
    assert_eq!(fields("store/Service"), ["store"]);
    assert_eq!(fields("database"), ["password"]);
    let dot = graph.dot();
    assert!(dot.contains(r#""api/Workload" -> "database" [label="password""#));
    assert!(dot.contains(r#""api/Workload" -> "store/Service" [label="store""#));
    assert_eq!(fields("settings"), ["message"]);
    assert!(
        graph
            .nodes
            .values()
            .all(|n| n.provider.name.as_deref() == Some("west"))
    );
    let node = &graph.nodes["api/Workload"];
    assert!(
        node.sources
            .first()
            .unwrap()
            .file
            .ends_with("declarations.rs")
    );
    for field in ["store", "password", "message"] {
        let source = node
            .sources
            .iter()
            .find(|s| s.binding.as_deref() == Some(field))
            .unwrap();
        let line = include_str!("declarations.rs")
            .lines()
            .nth(source.line as usize - 1)
            .unwrap();
        assert!(
            line[source.column as usize - 1..].starts_with(&format!("{field}:")),
            "{line}"
        );
    }
    assert_eq!(node.access.bindings["store"][0]["port"], 5432);
    assert_eq!(node.access.bindings["password"][0]["key"], Writer::KEY);
    assert_eq!(node.access.bindings["message"][0]["key"], Greeting::KEY);
    let additional = node.access.additional.as_ref().unwrap();
    assert_eq!(additional["automountServiceAccountToken"], false);
    assert_eq!(additional["securityContext"]["runAsNonRoot"], true);
    assert!(!additional.to_string().contains("reader"));
    assert!(node.unpinned.is_empty());
    assert_eq!(node.artifacts.len(), 1);
    assert_eq!(
        graph.nodes["store/Workload"].unpinned,
        ["containers[0].image"]
    );
    assert!(!graph.nodes.contains_key("api/Role"));
    let doc = app.document(&opts).await?;
    doc.check_closed()?;
    assert!(!doc.write().to_string().contains("stringData"));
    assert!(doc.check_isolated().is_err());
    Ok(())
}

#[tokio::test]
async fn deployments_wait_a_full_probe_period_even_with_whole_second_timestamps() -> Result<()> {
    let doc = app("hi").document(&Options::stage("preview")).await?;
    let props = doc.resource("api/Workload").unwrap().inputs.props.write();
    let spec = &props["manifest"]["spec"];
    let interval = spec["template"]["spec"]["containers"][0]["readinessProbe"]["periodSeconds"]
        .as_u64()
        .unwrap();
    let minimum = spec["minReadySeconds"].as_u64().unwrap();
    assert!(minimum > interval);
    assert!(spec["progressDeadlineSeconds"].as_u64().unwrap() > minimum);
    Ok(())
}

#[tokio::test]
async fn injected_config_updates_the_template_and_ambiguous_stage_slugs_do_not_alias() -> Result<()>
{
    async fn template(stage: &str, message: &'static str) -> Result<Value> {
        let doc = app(message).document(&Options::stage(stage)).await?;
        Ok(doc.resource("api/Workload").unwrap().inputs.props.write()["manifest"].clone())
    }
    let before = template("pr_test", "hello").await?;
    let after = template("pr_test", "hello again").await?;
    let different = template("pr-test", "hello again").await?;
    assert_ne!(before["spec"]["template"], after["spec"]["template"]);
    assert_ne!(
        after["metadata"]["namespace"],
        different["metadata"]["namespace"]
    );
    Ok(())
}

#[tokio::test]
async fn configuration_errors_are_local_and_explain_the_missing_key_or_port() {
    for case in ["missing", "port", "secret", "key", "variable"] {
        let stack = Stack::new("blog").program(move |cx| async move {
            let ns = Namespace::existing(&cx, "default");
            if case != "missing" {
                ns.existing_service("store", if case == "port" { 3306 } else { 5432 })?;
            }
            ns.config_map(
                "settings",
                [(
                    if case == "key" {
                        "unexpected"
                    } else {
                        "message"
                    },
                    "hi",
                )],
            )?;
            ns.random_secret(
                "database",
                &[if case == "secret" { "reader" } else { "writer" }],
            )?;
            let mut pod = Deployment::new("api", "api").bindings::<Api>();
            if case == "variable" {
                pod = pod.env("SPELTER_KEY_WRITER", "bad");
            }
            ns.deploy(pod)?;
            Ok(())
        });
        let err = stack.document(&Options::stage("dev")).await.unwrap_err();
        let wanted = match case {
            "missing" => "Service store",
            "port" => "store:5432",
            "secret" => "writer",
            "key" => "message",
            _ => "reserved",
        };
        assert!(err.to_string().contains(wanted), "{case} {err}");
    }
}

#[test]
fn raw_inputs_cannot_smuggle_secret_bodies_or_override_identity() {
    for body in [
        json!({"kind":"Secret","apiVersion":"v1","metadata":{"name":"private"},"data":{"token":"opaque"}}),
        json!({"kind":"Namespace","apiVersion":"v1","metadata":{"name":"default"}}),
        json!({"kind":"ConfigMap","apiVersion":"v1","metadata":{"uid":"opaque","name":"x"}}),
        json!({"kind":"ConfigMap","apiVersion":"v1","metadata":{"name":"x","annotations":"invalid"}}),
        json!({"kind":"ConfigMap","apiVersion":"v1","metadata":{"name":"x","namespace":".."}}),
        json!({"kind":"ConfigMap","apiVersion":"v1","metadata":{"name":"x","annotations":{"spelter.run/owner":"other"}}}),
    ] {
        assert!(Manifest::new(body).is_err());
    }
    let yaml = "apiVersion: v1\nkind: List\nitems:\n- kind: Secret\n  apiVersion: v1\n  metadata: { name: private }\n";
    assert!(Bundle::yaml("app", yaml).is_err());
}

#[tokio::test]
async fn unknown_custom_permissions_are_explicit_and_cluster_objects_are_opt_in() -> Result<()> {
    let make = |cluster| {
        Stack::new("blog").program(move |cx| async move {
            let ns = Namespace::existing(&cx, "shared");
            let role = json!({
                "apiVersion": "rbac.authorization.k8s.io/v1",
                "kind": "ClusterRole",
                "metadata": {"name": "read"},
                "rules": []
            });
            let bundle = Bundle::new("extension", [role])?;
            ns.install(if cluster {
                bundle.allow_cluster_objects()
            } else {
                bundle
            })?;
            ns.apply(
                "unknown",
                json!({
                    "apiVersion": "example.org/v1",
                    "kind": "Planet",
                    "metadata": {"name": "x"}
                }),
            )?;
            Ok(())
        })
    };
    let opts = Options::stage("dev");
    assert!(make(false).document(&opts).await.is_err());
    let graph = make(true).graph(&opts).await?;
    assert_eq!(graph.nodes["unknown"].access.additional, None);
    Ok(())
}

/// The pod's half of one program: started with what the deployer put in
/// the pod spec, the program runs, finds the process by its ID and runs it
/// with its fields connected.
#[tokio::test]
async fn a_pod_runs_the_process_its_program_declares_under_its_id() -> Result<()> {
    use spelter_kubernetes::{Image, Process};
    const TEST: &str = "a_pod_runs_the_process_its_program_declares_under_its_id";

    #[derive(Bindings)]
    struct Greeter {
        message: Greeting,
    }

    impl Process for Greeter {
        const NAME: &'static str = "greeter";

        async fn run(self) -> Result<()> {
            println!("greeted with {}", self.message.value());
            Ok(())
        }
    }

    let app = Stack::new("web").program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        ns.deploy(Image::from("example/app:1").job::<Greeter>())?;
        ns.config_map("settings", [("message", "good morning")])?;
        Ok(())
    });
    if std::env::var_os("SPELTER_TEST_POD").is_some() {
        // What App::main does when the provider has named the workload.
        let function = std::env::var(spelter::FUNCTION_ENV).unwrap();
        return app.serve(&function).await;
    }

    let doc = app.document(&Options::stage("dev")).await?;
    let manifest = doc
        .resource("greeter/Workload")
        .unwrap()
        .inputs
        .props
        .write();
    let template = &manifest["manifest"]["spec"]["template"]["spec"];
    let mut child = std::process::Command::new(std::env::current_exe()?);
    child
        .args(["--exact", TEST, "--nocapture"])
        .env("SPELTER_TEST_POD", "1")
        .env_remove("KUBECONFIG")
        .env_remove("SPELTER_KUBE_CONTEXT")
        .env_remove("SPELTER_STAGE");
    for var in template["containers"][0]["env"].as_array().unwrap() {
        let value = match var["valueFrom"]["configMapKeyRef"]["key"].as_str() {
            Some("message") => "good morning",
            _ => var["value"].as_str().unwrap(),
        };
        child.env(var["name"].as_str().unwrap(), value);
    }
    let output = child.output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("greeted with good morning"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn the_same_fields_connect_in_the_pod_without_cluster_credentials() -> Result<()> {
    const TEST: &str = "the_same_fields_connect_in_the_pod_without_cluster_credentials";
    if std::env::var_os("SPELTER_TEST_POD").is_some() {
        let client = spelter_kubernetes::connect::<spelter::Connected<Api>>().await?;
        assert_eq!(client.as_str(), "good morning at store:5432");
        return Ok(());
    }

    let doc = app("good morning").document(&Options::stage("dev")).await?;
    let manifest = doc.resource("api/Workload").unwrap().inputs.props.write();
    let env = manifest["manifest"]["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array()
        .unwrap();
    let mut child = std::process::Command::new(std::env::current_exe()?);
    child
        .args(["--exact", TEST])
        .env("SPELTER_TEST_POD", "1")
        .env_remove("KUBECONFIG")
        .env_remove("SPELTER_KUBE_CONTEXT");
    for var in env {
        let value = if var["valueFrom"]["secretKeyRef"]["key"] == "writer" {
            "test-only"
        } else if var["valueFrom"]["configMapKeyRef"]["key"] == "message" {
            "good morning"
        } else {
            var["value"].as_str().unwrap()
        };
        child.env(var["name"].as_str().unwrap(), value);
    }
    let output = child.output()?;
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed")
    );
    Ok(())
}

#[tokio::test]
async fn inspecting_a_rust_application_never_invokes_the_image_build() -> Result<()> {
    use spelter_kubernetes::{CronJob, Job, RustImage};
    // This binary intentionally does not exist. Discovery and graph inspection
    // must succeed before the Rust application can even compile for Linux.
    let app = Stack::new("offline").program(|cx| async move {
        let image = RustImage::new("unbuilt").build(&cx)?;
        let protected = cx.with_removal_policy(spelter::RemovalPolicy::Protect);
        RustImage::new("guarded").build(&protected)?;
        let ns = Namespace::stage(&cx)?;
        ns.deploy(Deployment::new("api", &image).port(8080))?;
        ns.deploy(Job::new("migration", &image))?;
        ns.deploy(CronJob::new("cleanup", &image, "0 * * * *"))?;
        Ok(())
    });
    let opts = Options::stage("preview");
    let graph = app.graph(&opts).await?;
    assert_eq!(graph.nodes["unbuilt-image"].unpinned, ["image"]);
    assert!(graph.nodes["unbuilt-image"].retain);
    assert!(!graph.nodes["unbuilt-image"].protect);
    assert!(graph.nodes["guarded-image"].protect);
    assert!(!graph.nodes["guarded-image"].retain);
    for id in ["api/Workload", "migration/Workload", "cleanup/Workload"] {
        let node = &graph.nodes[id];
        assert_eq!(node.unpinned, ["containers[0].image"]);
        let access = node.access.additional.as_ref().unwrap();
        assert_eq!(access["automountServiceAccountToken"], false);
        assert!(
            graph
                .edges
                .iter()
                .any(|e| e.from == id && e.to == "unbuilt-image")
        );
    }
    let raw = app.document(&opts).await?;
    assert!(raw.check_closed().is_err());
    Ok(())
}

#[tokio::test]
async fn one_image_id_cannot_request_two_different_rust_builds() {
    use spelter_kubernetes::RustImage;
    let app = Stack::new("offline").program(|cx| async move {
        RustImage::new("unbuilt").build(&cx)?;
        RustImage::new("unbuilt").feature("extended").build(&cx)?;
        Ok(())
    });
    let err = app.document(&Options::stage("preview")).await.unwrap_err();
    assert!(err.to_string().contains("different props"), "{err}");
}

spelter_kubernetes::generated_key!(pub Password, "private-db", "password");
secret_key!(pub Borrowed, "external", "token");

#[derive(Bindings)]
pub struct Credentials {
    pub password: Password,
    pub token: Borrowed,
}

#[tokio::test]
async fn credentials_follow_consumers_and_shared_generated_keys_have_one_owner() -> Result<()> {
    use spelter_kubernetes::generated_key;

    generated_key!(Collision, "private-db", "other");
    generated_key!(NotNeeded, "unused", "token");
    let build = |collision| {
        Stack::new("blog").program(move |cx| async move {
            let ns = Namespace::existing(&cx, "shared");
            ns.deploy(
                Deployment::new("db", "postgres")
                    .secret::<NotNeeded>("POSTGRES_PASSWORD")
                    .secret::<Password>("POSTGRES_PASSWORD"),
            )?;
            ns.deploy(Deployment::new("api", "server").bindings::<Credentials>())?;
            ns.deploy(Deployment::new("worker", "worker").bindings::<Credentials>())?;
            if collision {
                ns.deploy(Deployment::new("bad", "bad").secret::<Collision>("WRONG"))?;
            }
            Ok(())
        })
    };
    let opts = Options::stage("test");
    let graph = build(false).graph(&opts).await?;
    assert_eq!(
        graph
            .nodes
            .values()
            .filter(|n| n.kind == "Kubernetes.RandomSecret")
            .count(),
        1
    );
    assert!(!graph.nodes.contains_key("unused") && !graph.nodes.contains_key("external"));
    assert_eq!(graph.nodes["private-db"].kind, "Kubernetes.RandomSecret");
    let mut consumers = graph
        .edges
        .iter()
        .filter(|e| e.to == "private-db")
        .map(|e| e.from.as_str())
        .collect::<Vec<_>>();
    consumers.sort_unstable();
    assert_eq!(
        consumers,
        ["api/Workload", "db/Workload", "worker/Workload"]
    );
    assert_eq!(
        graph.nodes["api/Workload"].access.bindings["password"][0]["generated"],
        true
    );
    let error = build(true).document(&opts).await.unwrap_err();
    assert!(error.to_string().contains("private-db"), "{error}");
    Ok(())
}

#[tokio::test]
async fn the_separator_between_stack_and_stage_does_not_alias() -> Result<()> {
    async fn name(stack: &str, stage: &str) -> Result<Value> {
        let app = Stack::new(stack).program(|cx| async move {
            let ns = Namespace::stage(&cx)?;
            Ok(spelter::outputs! { name: ns.name() })
        });
        Ok(app.document(&Options::stage(stage)).await?.write()["outputs"]["name"].clone())
    }
    assert_eq!(name("blog", "demo").await?, "blog-demo");
    assert_ne!(
        name("my-blog", "demo").await?,
        name("my", "blog-demo").await?
    );
    Ok(())
}

#[tokio::test]
async fn calling_a_rust_service_passes_its_address_only() -> Result<()> {
    use spelter_kubernetes::{Image, Server, Service};

    #[derive(Bindings)]
    struct Account {
        password: Writer,
    }

    impl Server for Account {
        const SERVICE: &'static str = "account";
        const PORT: u16 = 8081;
        const READINESS: Option<&'static str> = Some("/health");

        async fn serve(self) -> Result<()> {
            let _key = self.password;
            panic!("must never run while declaring");
        }
    }

    #[derive(Bindings)]
    struct Proxy {
        account: Service<Account>,
    }

    let app = Stack::new("web").program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        let image = Image::from("example/app:1");
        ns.random_secret("database", &["writer"])?;
        ns.deploy(image.deployment::<Account>().args(["--serve"]))?;
        ns.deploy(Deployment::new("proxy", &image).bindings::<Proxy>())?;
        Ok(())
    });
    let options = Options::stage("test");
    let graph = app.graph(&options).await?;
    let proxy = graph.explain("proxy/Workload", &[])?;
    assert!(
        proxy
            .dependencies
            .iter()
            .any(|e| e.to == "account/Service" && e.bindings == ["account"])
    );
    assert!(proxy.dependencies.iter().all(|e| e.to != "database"));
    let doc = app.document(&options).await?.write();
    let resources = doc["resources"].as_array().unwrap();
    let find = |name| resources.iter().find(|r| r["id"] == name).unwrap();
    let container =
        &find("account/Workload")["props"]["manifest"]["spec"]["template"]["spec"]["containers"][0];
    // The pod runs this program, which finds the process by its ID.
    assert_eq!(container["args"], json!(["--serve"]));
    let env = container["env"].as_array().unwrap();
    for (name, value) in [
        ("SPELTER_FUNCTION", "account/Workload"),
        ("SPELTER_STAGE", "test"),
    ] {
        assert!(
            env.iter()
                .any(|var| var["name"] == name && var["value"] == value),
            "{env:?}"
        );
    }
    assert_eq!(container["ports"][0]["containerPort"], 8081);
    assert_eq!(container["readinessProbe"]["httpGet"]["path"], "/health");
    assert!(container.to_string().contains("secretKeyRef"));
    let caller = find("proxy/Workload");
    assert!(!caller.to_string().contains("secretKeyRef"));
    assert_eq!(caller["given"]["account"]["wiring"], "account:8081");

    // The Rust process owns the command, port and binding type. Replacing
    // any one of them would disconnect the contract from the running pod.
    for mode in ["command", "port", "bindings"] {
        let invalid = Stack::new("web").program(move |cx| async move {
            let ns = Namespace::stage(&cx)?;
            ns.random_secret("database", &["writer"])?;
            let app = Image::from("example/app:1").deployment::<Account>();
            ns.deploy(match mode {
                "command" => app.command(["other"]),
                "port" => app.port(1234),
                "bindings" => app.bindings::<Proxy>(),
                _ => unreachable!(),
            })?;
            Ok(())
        });
        let error = invalid.document(&options).await.err().unwrap();
        assert!(error.to_string().contains("account"), "{mode}: {error}");
    }

    let proxy = Proxy {
        account: Service::connect("account:8081".into(), &()).await?,
    };
    assert_eq!(proxy.account.clone().address(), "account:8081");
    assert!(
        Service::<Account>::connect("elsewhere:8081".into(), &())
            .await
            .is_err()
    );
    assert!(
        Service::<Account>::connect("account:8082".into(), &())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn contradictory_values_for_one_config_key_are_an_error_before_build() {
    let program = Stack::new("settings").program(|cx| async move {
        Namespace::stage(&cx)?.config_map("page", [("title", "first"), ("title", "second")])?;
        Ok(())
    });
    let error = program
        .document(&Options::stage("test"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("page") && error.contains("title"), "{error}");
    assert!(!error.contains("first") && !error.contains("second"));
}

#[tokio::test]
async fn key_rules_apply_to_raw_manifests_and_borrowed_sources() {
    for invalid in ["", ".", "..hidden", "a/b", "a b", &"x".repeat(254)] {
        assert!(
            Manifest::new(json!({
                "apiVersion":"v1", "kind":"ConfigMap", "metadata":{"name":"settings"},
                "data":{(invalid):"value"}
            }))
            .is_err()
        );
        for secret in [true, false] {
            let key = invalid.to_owned();
            let app = Stack::new("web").program(move |cx| {
                let key = key.clone();
                async move {
                    let pod = Deployment::new("api", "api");
                    let pod = if secret {
                        pod.secret_key("TOKEN", "shared", &key)
                    } else {
                        pod.config_key("PORT", "shared", &key)
                    };
                    Namespace::existing(&cx, "demo").deploy(pod)?;
                    Ok(())
                }
            });
            let err = app.document(&Options::stage("dev")).await.unwrap_err();
            assert!(err.to_string().contains("invalid key"), "{err}");
        }
    }
    assert!(
        Manifest::new(json!({
            "apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"shared"},
            "data":{"page":"one"},"binaryData":{"page":"dHdv"}
        }))
        .is_err()
    );
    assert!(
        Manifest::new(json!({
            "apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"shared"},
            "data":{".env":"ok","page-title_2.txt":"ok",("a".repeat(253)):"ok"}
        }))
        .is_ok()
    );
}

#[tokio::test]
async fn only_an_explicit_replica_count_is_declared() -> Result<()> {
    async fn replicas(configure: fn(Deployment) -> Deployment) -> Result<Value> {
        let app = Stack::new("web").program(move |cx| async move {
            Namespace::existing(&cx, "demo").deploy(configure(Deployment::new("api", "api")))?;
            Ok(())
        });
        let doc = app.document(&Options::stage("dev")).await?;
        let props = doc.resource("api/Workload").unwrap().inputs.props.write();
        Ok(props["manifest"]["spec"]["replicas"].clone())
    }
    assert_eq!(replicas(|d| d).await?, Value::Null);
    assert_eq!(replicas(|d| d.replicas(3)).await?, 3);
    // A default from Process::configure gives way to a stage's choice.
    assert_eq!(replicas(|d| d.replicas(3).autoscaled()).await?, Value::Null);
    let error = replicas(|d| d.autoscaled().replicas(3)).await.unwrap_err();
    assert!(error.to_string().contains("autoscaled"), "{error}");
    Ok(())
}

#[tokio::test]
async fn declaration_order_does_not_change_the_document() -> Result<()> {
    fn app(consumers_first: bool) -> spelter::App {
        Stack::new("blog").program(move |cx| async move {
            let ns = Namespace::stage(&cx)?;
            let reference = format!("example/api@sha256:{}", "0123456789abcdef".repeat(4));
            let consumer = || {
                Deployment::new("api", reference.clone())
                    .bindings::<spelter::Connected<Api>>()
                    .port(8080)
            };
            if consumers_first {
                ns.deploy(consumer())?;
            }
            ns.random_secret("database", &["reader", "writer"])?;
            ns.config_map("settings", [("message", "hi")])?;
            ns.deploy(Deployment::service::<Store>("postgres:18"))?;
            if !consumers_first {
                ns.deploy(consumer())?;
            }
            Ok(())
        })
    }
    // The document lists resources in declaration order. Compare by ID.
    async fn resources(consumers_first: bool) -> Result<Value> {
        let doc = app(consumers_first)
            .document(&Options::stage("dev"))
            .await?
            .write();
        let mut resources = doc["resources"].as_array().unwrap().clone();
        resources.sort_by_key(|r| r["id"].as_str().unwrap().to_owned());
        Ok(Value::Array(resources))
    }
    let expected = resources(false).await?;
    assert_eq!(resources(true).await?, expected);
    let api = expected
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "api/Workload")
        .unwrap();
    assert!(api["props"]["manifest"]["spec"]["template"]["metadata"]["annotations"]
        ["spelter.run/config"]
        .is_string());
    let graph = app(true).graph(&Options::stage("dev")).await?;
    let explain = graph.explain("api/Workload", &[])?;
    for (id, field) in [
        ("settings", "message"),
        ("database", "password"),
        ("store/Service", "store"),
    ] {
        assert!(
            explain
                .dependencies
                .iter()
                .any(|e| e.to == id && e.bindings == [field]),
            "{id}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_namespace_kept_past_the_program_still_completes_its_workloads() -> Result<()> {
    let app = Stack::new("blog").program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        ns.config_map("settings", [("message", "hi")])?;
        ns.deploy(
            Deployment::new("api", "api")
                .config_key("MESSAGE", "settings", "message")
                .port(8080),
        )?;
        // A clone that outlives the program, as a closure that runs at
        // deploy time keeps it.
        let kept = ns.clone();
        cx.action("audit", "v1", move |_: String| {
            let _ = kept.name();
            async { Ok(()) }
        });
        Ok(())
    });
    let doc = app.document(&Options::stage("dev")).await?;
    assert!(doc.resource("api/Workload").is_some());
    Ok(())
}

#[tokio::test]
async fn work_left_for_the_end_of_the_program_reports_its_own_error() {
    let app = Stack::new("blog").program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        ns.deploy(Deployment::new("api", "api").config_key("MESSAGE", "setings", "message"))?;
        ns.config_map("settings", [("message", "hi")])?;
        ns.rotate_secret("session", 1)?;
        Ok(())
    });
    let error = app
        .document(&Options::stage("dev"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("did you mean ConfigMap settings")
            && error.contains("rotate_secret names session"),
        "{error}"
    );
    // Nothing else: no second, vaguer error about what it did not declare.
    assert_eq!(error.lines().count(), 2, "{error}");
}

config_key!(Misspelled, "setings", "message");
config_key!(Shared, "shared-settings", "message");

#[tokio::test]
async fn an_undeclared_config_map_must_be_declared_or_borrowed_explicitly() -> Result<()> {
    async fn error<B: Bindings<spelter_kubernetes::Pod> + 'static>(borrow: bool) -> Option<String> {
        let app = Stack::new("blog").program(move |cx| async move {
            let ns = Namespace::stage(&cx)?;
            ns.deploy(Deployment::new("api", "api").bindings::<B>())?;
            ns.config_map("settings", [("message", "hi")])?;
            if borrow {
                ns.existing_config_map("shared-settings")?;
            }
            Ok(())
        });
        let result = app.document(&Options::stage("dev")).await;
        result.err().map(|e| e.to_string())
    }
    // A near miss of a declared name is probably a typo.
    let typo = error::<Misspelled>(false).await.unwrap();
    assert!(
        typo.contains("setings") && typo.contains("did you mean ConfigMap settings"),
        "{typo}"
    );
    // Nothing similar is declared, so it probably belongs to someone else.
    let foreign = error::<Shared>(false).await.unwrap();
    assert!(
        foreign.contains(r#"existing_config_map("shared-settings")"#),
        "{foreign}"
    );
    assert_eq!(error::<Shared>(true).await, None);
    Ok(())
}
