//! Offline contracts. These must work with neither a kubeconfig nor state.

use serde_json::{Value, json};
use spelter::{Bindings, Connected, Options, Result, Stack};
use spelter_kubernetes::{
    Bundle, CronJob, Deployment, Job, Kubernetes, Manifest, Namespace, RustImage, Service,
    config_key, secret_key, service,
};

service!(Store, "store", 5432);
secret_key!(Writer, "database", "writer");
config_key!(Greeting, "settings", "message");

/// A handler for workloads whose code never runs in these tests.
async fn idle<B>(_: B) -> Result<()> {
    Ok(())
}

const STORE: &str =
    "example/store@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

spelter::declare! {
    StoreServer: Deployment = Deployment::new("store").image(STORE).port(5432);
    ApiServer: Deployment<Connected<Api>> = Deployment::new("api").handler(answer).port(8080);
}

#[derive(Bindings)]
struct Api {
    store: Service<StoreServer>,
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

/// What the pod does with its client: say what it was given.
async fn answer(api: Connected<Api>) -> Result<()> {
    println!("answered {}", api.as_str());
    Ok(())
}

fn app(message: &'static str) -> spelter::App {
    Stack::new("blog")
        .provide_as("west", Kubernetes::context("never-connect"))
        .program(move |cx| async move {
            let ns = Namespace::stage(&cx.with_provider::<Kubernetes>("west"))?;
            ns.random_secret("database", &["reader", "writer"])?;
            ns.config_map("settings", [("message", message)])?;
            ns.add(StoreServer);
            ns.add(ApiServer);
            Ok(())
        })
}

#[tokio::test]
async fn typed_bindings_preserve_origins_and_require_only_named_keys() -> Result<()> {
    let opts = Options::stage("preview_42");
    let app = app("hi");
    let graph = app.graph(&opts).await?;
    let explain = graph.explain("api", &[])?;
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
    assert!(dot.contains(r#""api" -> "database" [label="password""#));
    assert!(dot.contains(r#""api" -> "store/Service" [label="store""#));
    assert_eq!(fields("settings"), ["message"]);
    assert!(
        graph
            .nodes
            .values()
            .all(|n| n.provider.name.as_deref() == Some("west"))
    );
    let node = &graph.nodes["api"];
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
    // The handler's image is this program, built when the stack is planned.
    assert_eq!(node.unpinned, ["containers[0].image"]);
    let store = &graph.nodes["store"];
    assert!(store.unpinned.is_empty());
    assert_eq!(store.artifacts.len(), 1);
    assert!(!graph.nodes.contains_key("api/Role"));
    let doc = app.document(&opts).await?;
    assert!(!doc.write().to_string().contains("stringData"));
    assert!(doc.check_isolated().is_err());
    Ok(())
}

#[tokio::test]
async fn deployments_wait_a_full_probe_period_even_with_whole_second_timestamps() -> Result<()> {
    let doc = app("hi").document(&Options::stage("preview")).await?;
    let props = doc.resource("api").unwrap().inputs.props.write();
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
        Ok(doc.resource("api").unwrap().inputs.props.write()["manifest"].clone())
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

/// What a client of a Service that another owner manages is given. Only
/// declared: its code never runs here.
#[allow(dead_code)]
#[derive(Bindings)]
struct Client {
    store: Store,
    password: Writer,
    message: Greeting,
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
            let mut pod = Deployment::new("api").handler(idle::<Client>);
            if case == "variable" {
                pod = pod.env("SPELTER_KEY_WRITER", "bad");
            }
            ns.add(pod);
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
        json!({"kind":"ConfigMap","apiVersion":"v1","metadata":{"name":"x","annotations":{"spelter.run/stack":"other/test"}}}),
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
/// the pod spec, the program runs, finds the workload by its ID and runs
/// its handler with its fields connected, without cluster credentials.
#[tokio::test]
async fn the_same_fields_connect_in_the_pod_without_cluster_credentials() -> Result<()> {
    const TEST: &str = "the_same_fields_connect_in_the_pod_without_cluster_credentials";
    if std::env::var_os("SPELTER_TEST_POD").is_some() {
        // What App::main does when the provider has named the workload.
        let function = std::env::var(spelter::FUNCTION_ENV).unwrap();
        return app("good morning").serve(&function).await;
    }

    let doc = app("good morning").document(&Options::stage("dev")).await?;
    let manifest = doc.resource("api").unwrap().inputs.props.write();
    let env = manifest["manifest"]["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array()
        .unwrap();
    let mut child = std::process::Command::new(std::env::current_exe()?);
    child
        .args(["--exact", TEST, "--nocapture"])
        .env("SPELTER_TEST_POD", "1")
        .env_remove("KUBECONFIG")
        .env_remove("SPELTER_KUBE_CONTEXT")
        .env_remove("SPELTER_STAGE");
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
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("answered good morning at store:5432"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn inspecting_a_rust_application_never_invokes_the_image_build() -> Result<()> {
    // This binary intentionally does not exist. Discovery and graph inspection
    // must succeed before the Rust application can even compile for Linux.
    let app = Stack::new("offline").program(|cx| async move {
        let image = || RustImage::new().binary("unbuilt");
        let protected = cx.with_removal_policy(spelter::RemovalPolicy::Protect);
        RustImage::new().binary("guarded").deliver(&protected)?;
        let ns = Namespace::stage(&cx)?;
        ns.add(
            Deployment::new("api")
                .handler(idle::<()>)
                .port(8080)
                .build(image()),
        );
        ns.add(Job::new("migration").handler(idle::<()>).build(image()));
        ns.add(
            CronJob::new("cleanup", "0 * * * *")
                .handler(idle::<()>)
                .build(image()),
        );
        Ok(())
    });
    let opts = Options::stage("preview");
    let graph = app.graph(&opts).await?;
    assert_eq!(graph.nodes["unbuilt-image"].unpinned, ["image"]);
    assert!(graph.nodes["unbuilt-image"].on_removal.retains());
    assert!(!graph.nodes["unbuilt-image"].protect);
    assert!(graph.nodes["guarded-image"].protect);
    assert!(!graph.nodes["guarded-image"].on_removal.retains());
    for id in ["api", "migration", "cleanup"] {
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
    let app = Stack::new("offline").program(|cx| async move {
        RustImage::new().binary("unbuilt").deliver(&cx)?;
        RustImage::new()
            .binary("unbuilt")
            .feature("extended")
            .deliver(&cx)?;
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
            ns.add(
                Deployment::new("db")
                    .image("postgres")
                    .secret::<NotNeeded>("POSTGRES_PASSWORD")
                    .secret::<Password>("POSTGRES_PASSWORD"),
            );
            ns.add(Deployment::new("api").handler(idle::<Credentials>));
            ns.add(Deployment::new("worker").handler(idle::<Credentials>));
            if collision {
                ns.add(
                    Deployment::new("bad")
                        .image("bad")
                        .secret::<Collision>("WRONG"),
                );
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
    assert_eq!(consumers, ["api", "db", "worker"]);
    assert_eq!(
        graph.nodes["api"].access.bindings["password"][0]["generated"],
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

#[derive(Bindings)]
struct Account {
    password: Writer,
}

async fn account(account: Account) -> Result<axum::Router> {
    let _key = account.password;
    panic!("must never run while declaring");
}

spelter::declare! {
    AccountService: Deployment<Account> =
        Deployment::new("account").handler(account).port(8081).readiness("/health");
}

#[derive(Bindings)]
struct Proxy {
    account: Service<AccountService>,
}

#[tokio::test]
async fn calling_a_rust_service_passes_its_address_only() -> Result<()> {
    let app = Stack::new("web").program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        ns.random_secret("database", &["writer"])?;
        ns.add(AccountService);
        ns.add(Deployment::new("proxy").handler(idle::<Proxy>));
        Ok(())
    });
    let options = Options::stage("test");
    let graph = app.graph(&options).await?;
    let proxy = graph.explain("proxy", &[])?;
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
        &find("account")["props"]["manifest"]["spec"]["template"]["spec"]["containers"][0];
    // The pod runs this program, which finds the handler by its ID.
    assert!(container["args"].is_null() && container["command"].is_null());
    let env = container["env"].as_array().unwrap();
    for (name, value) in [("SPELTER_FUNCTION", "account"), ("SPELTER_STAGE", "test")] {
        assert!(
            env.iter()
                .any(|var| var["name"] == name && var["value"] == value),
            "{env:?}"
        );
    }
    // The name and port are stated once, in the declaration, and the
    // caller's wiring reads them from there.
    assert_eq!(container["ports"][0]["containerPort"], 8081);
    assert_eq!(container["readinessProbe"]["httpGet"]["path"], "/health");
    assert!(container.to_string().contains("secretKeyRef"));
    let service = &find("account/Service")["props"]["manifest"];
    assert_eq!(service["spec"]["ports"][0]["port"], 8081);
    let caller = find("proxy");
    assert!(!caller.to_string().contains("secretKeyRef"));
    assert_eq!(caller["given"]["account"]["wiring"], "account:8081");

    let proxy = Proxy {
        account: Service::connect("account:8081".into(), &()).await?,
    };
    let account = proxy.account.clone();
    assert_eq!(account.address(), "account:8081");
    assert_eq!((account.host(), account.port()), ("account", 8081));
    for wired in ["account", ":8081", "account:port"] {
        let connected = Service::<AccountService>::connect(wired.into(), &()).await;
        assert!(connected.is_err(), "{wired}");
    }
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
                    let pod = Deployment::new("api").image("api");
                    let pod = if secret {
                        pod.secret_key("TOKEN", "shared", &key)
                    } else {
                        pod.config_key("PORT", "shared", &key)
                    };
                    Namespace::existing(&cx, "demo").add(pod);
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
            let api = configure(Deployment::new("api").image("api"));
            Namespace::existing(&cx, "demo").add(api);
            Ok(())
        });
        let doc = app.document(&Options::stage("dev")).await?;
        let props = doc.resource("api").unwrap().inputs.props.write();
        Ok(props["manifest"]["spec"]["replicas"].clone())
    }
    assert_eq!(replicas(|d| d).await?, Value::Null);
    assert_eq!(replicas(|d| d.replicas(3)).await?, 3);
    // A count in the declaration gives way to a stage's choice.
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
            if consumers_first {
                ns.add(ApiServer);
            }
            ns.random_secret("database", &["reader", "writer"])?;
            ns.config_map("settings", [("message", "hi")])?;
            ns.add(StoreServer);
            if !consumers_first {
                ns.add(ApiServer);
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
        .find(|r| r["id"] == "api")
        .unwrap();
    assert!(api["props"]["manifest"]["spec"]["template"]["metadata"]["annotations"]
        ["spelter.run/config"]
        .is_string());
    let graph = app(true).graph(&Options::stage("dev")).await?;
    let explain = graph.explain("api", &[])?;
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
        ns.add(
            Deployment::new("api")
                .image("api")
                .config_key("MESSAGE", "settings", "message")
                .port(8080),
        );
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
    assert!(doc.resource("api").is_some());
    Ok(())
}

#[tokio::test]
async fn work_left_for_the_end_of_the_program_reports_its_own_error() {
    let app = Stack::new("blog").program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        ns.add(
            Deployment::new("api")
                .image("api")
                .config_key("MESSAGE", "setings", "message"),
        );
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
            ns.add(Deployment::new("api").handler(idle::<B>));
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

#[tokio::test]
async fn an_http_handler_is_served_on_8080_and_asked_at_ready() -> Result<()> {
    async fn routes(_: ()) -> Result<axum::Router> {
        Ok(axum::Router::new())
    }
    let app = Stack::new("web").program(|cx| async move {
        let web = Namespace::stage(&cx)?.add(Deployment::new("web").handler(routes));
        Ok(spelter::outputs! { service: web.name(), port: web.port() })
    });
    let doc = app.document(&Options::stage("dev")).await?.write();
    assert_eq!(doc["outputs"], json!({"service":"web","port":8080}));
    let resources = doc["resources"].as_array().unwrap();
    let find = |name| resources.iter().find(|r| r["id"] == name).unwrap();
    let container = &find("web")["props"]["manifest"]["spec"]["template"]["spec"]["containers"][0];
    assert_eq!(container["ports"][0]["containerPort"], 8080);
    assert_eq!(container["readinessProbe"]["httpGet"]["path"], "/ready");
    let service = &find("web/Service")["props"]["manifest"];
    assert_eq!(service["spec"]["ports"][0]["port"], 8080);
    assert!(resources.iter().any(|r| r["id"] == "web/Account"));
    Ok(())
}

#[tokio::test]
async fn the_programs_workloads_wait_for_a_job_that_runs_first() -> Result<()> {
    let app = Stack::new("web").program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        ns.add(Deployment::new("web").handler(idle::<()>));
        ns.add(CronJob::new("nightly", "0 3 * * *").handler(idle::<()>));
        ns.add(Job::new("report").handler(idle::<()>));
        // Added after what waits for it: the order does not matter.
        ns.add(Job::new("migrate").handler(idle::<()>).runs_first());
        ns.add(StoreServer);
        Ok(())
    });
    let graph = app.graph(&Options::stage("dev")).await?;
    let waits = |id: &str| {
        graph
            .edges
            .iter()
            .any(|e| e.from == id && e.to == "migrate")
    };
    assert!(waits("web") && waits("nightly") && waits("report"));
    // A database from an image is what the migration needs, not a waiter.
    assert!(!waits("store") && !waits("migrate"));
    Ok(())
}

spelter::declare! {
    Worker: Deployment = Deployment::new("worker").image("worker");
}

#[allow(dead_code)]
#[derive(Bindings)]
struct Caller {
    worker: Service<Worker>,
}

#[tokio::test]
async fn a_workload_is_added_to_a_namespace_and_a_caller_needs_its_port() {
    async fn report(app: spelter::App) -> String {
        let result = app.document(&Options::stage("dev")).await;
        result.unwrap_err().to_string()
    }
    let alone = Stack::new("web").program(|cx| async move {
        cx.add(Deployment::new("web").image("web"));
        Ok(())
    });
    let error = report(alone).await;
    assert!(error.contains("ns.add"), "{error}");

    let caller = Stack::new("web").program(|cx| async move {
        let ns = Namespace::stage(&cx)?;
        ns.add(Worker);
        ns.add(Deployment::new("caller").handler(idle::<Caller>));
        Ok(())
    });
    let error = report(caller).await;
    assert!(error.contains("worker has no Service"), "{error}");
}

#[tokio::test]
async fn what_cannot_be_recreated_is_retained_unless_the_program_says_otherwise() -> Result<()> {
    use spelter::RemovalPolicy;
    fn claim(name: &str) -> Value {
        json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":name},
            "spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}})
    }
    let app = |disposable: bool| {
        Stack::new("data").program(move |cx| async move {
            let ns = Namespace::stage(&cx)?;
            let ns = if disposable { ns.destroy() } else { ns };
            ns.apply("data", claim("data"))?;
            ns.apply_with("scratch", claim("scratch"), RemovalPolicy::Destroy)?;
            let labels = json!({"app":"db"});
            ns.apply("db", json!({"apiVersion":"apps/v1","kind":"StatefulSet","metadata":{"name":"db"},
                "spec":{"serviceName":"db","selector":{"matchLabels":labels},
                    "template":{"metadata":{"labels":labels},"spec":{"containers":[{"name":"db","image":"db"}]}}}}))?;
            ns.config_map("settings", [("mode", "demo")])?;
            let kept = json!({"apiVersion":"v1","kind":"ConfigMap",
                "metadata":{"name":"kept","annotations":{"helm.sh/resource-policy":"keep"}}});
            let definition = json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
                "metadata":{"name":"badges.example.org"},
                "spec":{"group":"example.org","scope":"Namespaced","names":{"kind":"Badge","plural":"badges"},
                    "versions":[{"name":"v1","served":true,"storage":true,
                        "schema":{"openAPIV3Schema":{"type":"object"}}}]}});
            ns.install(Bundle::new("chart", [kept, definition])?.allow_cluster_objects())?;
            let protected = cx.scope("guarded").with_removal_policy(RemovalPolicy::Protect);
            Namespace::existing(&protected, "shared").apply("claim", claim("claim"))?;
            Ok(())
        })
    };
    let document = app(false).document(&Options::stage("dev")).await?;
    let policy = |name: &str| {
        let resource = document
            .resources
            .iter()
            .find(|r| r.id == name || r.id.contains(&format!("-{name}-")))
            .unwrap_or_else(|| panic!("{name}"));
        (resource.on_removal.retains(), resource.protect)
    };
    let kept = (true, false);
    assert_eq!(policy("Namespace"), kept);
    assert_eq!(policy("data"), kept);
    assert_eq!(policy("db"), kept);
    assert_eq!(policy("badges.example.org"), kept);
    // Helm would keep it, so Spelter keeps it too.
    assert_eq!(policy("kept"), kept);
    // What the program says on the object, and what can be recreated.
    assert_eq!(policy("scratch"), (false, false));
    assert_eq!(policy("settings"), (false, false));
    // A protecting scope still protects.
    assert_eq!(policy("guarded/claim"), (false, true));

    let disposable = app(true).document(&Options::stage("dev")).await?;
    let namespace = disposable.resource("Namespace").unwrap();
    assert!(!namespace.on_removal.retains() && !namespace.protect);
    Ok(())
}

/// A namespace that may go takes everything in it, so what holds data in
/// it goes too, and a plan says so for each claim rather than retain one
/// that the namespace's deletion takes anyway.
#[tokio::test]
async fn what_holds_data_follows_a_namespace_that_may_go() -> Result<()> {
    let claim = json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":"data"},
        "spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}});
    let app = {
        let claim = claim.clone();
        Stack::new("data").program(move |cx| {
            let claim = claim.clone();
            async move {
                let ns = Namespace::stage(&cx)?.destroy();
                ns.apply("data", claim)?;
                Ok(())
            }
        })
    };
    let document = app.document(&Options::stage("dev")).await?;
    for id in ["Namespace", "data"] {
        let resource = document.resource(id).unwrap();
        assert!(!resource.on_removal.retains() && !resource.protect, "{id}");
    }

    // Saying so after something is in it would leave that retained.
    let late = Stack::new("data").program(move |cx| {
        let claim = claim.clone();
        async move {
            let ns = Namespace::stage(&cx)?;
            ns.apply("data", claim)?;
            let _ = ns.destroy();
            Ok(())
        }
    });
    let error = late
        .document(&Options::stage("dev"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("before"), "{error}");
    Ok(())
}

fn claim(name: &str) -> Value {
    json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":name},
        "spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}})
}

/// One thing a stage's namespace can hold, for the tests below.
#[derive(Clone, Copy, Debug)]
enum Content {
    Settings,
    KeptSettings,
    Claim,
    ClaimLetGo,
    Workload,
    KeptWorkload,
    StatefulSet,
    KeptByHelm,
}

const CONTENTS: [Content; 8] = [
    Content::Settings,
    Content::KeptSettings,
    Content::Claim,
    Content::ClaimLetGo,
    Content::Workload,
    Content::KeptWorkload,
    Content::StatefulSet,
    Content::KeptByHelm,
];

/// A stage whose namespace makes `choice`, on a scope with `scope`, and
/// holds `content`. Each is declared after the namespace is created.
fn stage(
    choice: Option<spelter::RemovalPolicy>,
    scope: Option<spelter::RemovalPolicy>,
    content: Content,
) -> spelter::App {
    use spelter::{RemovalPolicy, ResourceExt};
    Stack::new("data").program(move |cx| async move {
        let cx = match scope {
            Some(policy) => cx.with_removal_policy(policy),
            None => cx,
        };
        let ns = Namespace::stage(&cx)?;
        let ns = match choice {
            Some(RemovalPolicy::Destroy) => ns.destroy(),
            Some(RemovalPolicy::Protect) => ns.protect(),
            _ => ns,
        };
        let labels = json!({"app":"db"});
        match content {
            Content::Settings => drop(ns.config_map("settings", [("mode", "demo")])?),
            Content::KeptSettings => drop(ns.apply_with(
                "settings",
                json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"settings"}}),
                RemovalPolicy::Retain,
            )?),
            Content::Claim => drop(ns.apply("data", claim("data"))?),
            Content::ClaimLetGo => {
                drop(ns.apply_with("data", claim("data"), RemovalPolicy::Destroy)?)
            }
            Content::Workload => drop(ns.add(Deployment::new("web").image("web"))),
            Content::KeptWorkload => drop(ns.add(Deployment::new("web").image("web").retain())),
            Content::StatefulSet => drop(ns.apply(
                "db",
                json!({"apiVersion":"apps/v1",
                "kind":"StatefulSet","metadata":{"name":"db"},
                "spec":{"serviceName":"db","selector":{"matchLabels":labels},
                    "template":{"metadata":{"labels":labels},"spec":{"containers":[
                        {"name":"db","image":"db"}]}}}}),
            )?),
            Content::KeptByHelm => drop(ns.install(Bundle::new(
                "chart",
                [json!({"apiVersion":"v1","kind":"ConfigMap",
                    "metadata":{"name":"kept","annotations":{"helm.sh/resource-policy":"keep"}}})],
            )?)?),
        }
        Ok(())
    })
}

/// A dedicated namespace is kept only when something kept is declared in
/// it, by default or by the program's choice, and goes with its stage
/// otherwise.
#[tokio::test]
async fn a_namespace_is_kept_only_when_something_kept_is_declared_in_it() -> Result<()> {
    use spelter::RemovalPolicy;
    for (content, kept) in [
        (Content::Settings, false),
        (Content::ClaimLetGo, false),
        (Content::Workload, false),
        (Content::KeptSettings, true),
        (Content::Claim, true),
        (Content::KeptWorkload, true),
        (Content::StatefulSet, true),
        (Content::KeptByHelm, true),
    ] {
        let document = stage(None, None, content)
            .document(&Options::stage("dev"))
            .await?;
        let namespace = document.resource("Namespace").unwrap();
        assert_eq!(
            (namespace.on_removal.retains(), namespace.protect),
            (kept, false),
            "{content:?}"
        );
    }
    // A scope's policy keeps the namespace as it keeps anything else.
    for (policy, expected) in [
        (RemovalPolicy::Retain, (true, false)),
        (RemovalPolicy::Protect, (false, true)),
        (RemovalPolicy::Destroy, (false, false)),
    ] {
        let document = stage(None, Some(policy), Content::Settings)
            .document(&Options::stage("dev"))
            .await?;
        let namespace = document.resource("Namespace").unwrap();
        assert_eq!(
            (namespace.on_removal.retains(), namespace.protect),
            expected,
            "{policy:?}"
        );
    }
    Ok(())
}

/// A namespace declared to go refuses to hold what is kept, by its own
/// choice or its scope's, and names both.
#[tokio::test]
async fn a_namespace_declared_to_go_refuses_to_hold_what_is_kept() {
    use spelter::RemovalPolicy;
    for (scope, content, id) in [
        (None, Content::KeptSettings, "settings"),
        (None, Content::KeptWorkload, "web"),
        (Some(RemovalPolicy::Retain), Content::Settings, "settings"),
        (Some(RemovalPolicy::Protect), Content::Workload, "web"),
    ] {
        let error = stage(Some(RemovalPolicy::Destroy), scope, content)
            .document(&Options::stage("dev"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("namespace data-dev") && error.contains(&format!("{id} (")),
            "{content:?} {scope:?}: {error}"
        );
    }
}

/// The invariant: a plan never calls retained an object inside a namespace
/// that the same plan deletes. Whatever the namespace chooses, its scope
/// says and it holds, the program is either refused or every object in a
/// namespace that goes goes too.
#[tokio::test]
async fn nothing_kept_is_declared_inside_a_namespace_that_goes() -> Result<()> {
    use spelter::RemovalPolicy;
    let policies = [
        None,
        Some(RemovalPolicy::Destroy),
        Some(RemovalPolicy::Retain),
        Some(RemovalPolicy::Protect),
    ];
    let mut accepted = 0;
    for choice in policies {
        for scope in policies {
            for content in CONTENTS {
                let Ok(document) = stage(choice, scope, content)
                    .document(&Options::stage("dev"))
                    .await
                else {
                    continue;
                };
                accepted += 1;
                let namespace = document.resource("Namespace").unwrap();
                if namespace.on_removal.retains() || namespace.protect {
                    continue;
                }
                for resource in &document.resources {
                    let inside = resource.inputs.props.as_plain().is_some_and(|props| {
                        props["manifest"]["metadata"]["namespace"] == "data-dev"
                    });
                    assert!(
                        !inside || !(resource.on_removal.retains() || resource.protect),
                        "{} is kept in a namespace that goes: {choice:?} {scope:?} {content:?}",
                        resource.id
                    );
                }
            }
        }
    }
    assert!(accepted > 64, "{accepted}");
    Ok(())
}

async fn backend(_: ()) -> Result<axum::Router> {
    Ok(axum::Router::new())
}

spelter::declare! {
    Backend: Deployment<()> = Deployment::new("backend").handler(backend);
}

#[allow(dead_code)]
#[derive(Bindings)]
struct Front {
    backend: Service<Backend>,
}

async fn mistakes(program: fn(&Namespace) -> Result<()>) -> String {
    let app = Stack::new("web").program(move |cx| async move {
        program(&Namespace::stage(&cx)?)?;
        Ok(())
    });
    app.document(&Options::stage("dev"))
        .await
        .unwrap_err()
        .to_string()
}

/// A caller that binds `Service<Backend>` while nothing adds `Backend` is
/// told to add it, and where the caller was added.
#[tokio::test]
async fn a_missing_service_names_the_ns_add_that_declares_it() {
    let line = line!() + 2;
    let error = mistakes(|ns| {
        ns.add(Deployment::new("front").handler(idle::<Front>));
        Ok(())
    })
    .await;
    assert!(
        error.contains("ns.add(Backend)")
            && error.contains(&format!(
                "ns.add(Deployment<Front>) at {}:{line}:12",
                file!()
            ))
            && !error.contains("existing_service"),
        "{error}"
    );
}

/// `ns.add` collects its mistakes with where each was made and reports them
/// together, as `cx.add` does, and an ID that is not a Kubernetes name is
/// refused rather than changed.
#[tokio::test]
async fn ns_add_collects_mistakes_and_refuses_ids_that_are_not_names() {
    let error = mistakes(|ns| {
        ns.add(Deployment::new("Bad_Name").image("web"));
        ns.add(Deployment::new("root").image("web").run_as(0));
        Ok(())
    })
    .await;
    assert!(
        error.contains("\"Bad_Name\" is its Kubernetes name")
            && error.contains("DNS label")
            && !error.contains("bad-name-")
            && error.contains("non-root UID"),
        "{error}"
    );
    assert_eq!(
        error.matches("ns.add(Deployment) at ").count(),
        2,
        "{error}"
    );
    let error = mistakes(|ns| {
        ns.config_map("Settings", [("mode", "demo")])?;
        Ok(())
    })
    .await;
    assert!(error.contains("the ConfigMap ID \"Settings\""), "{error}");
}

/// Two workloads with one name are reported with both places.
#[tokio::test]
async fn two_workloads_with_one_name_name_both_places() {
    let first = line!() + 2;
    let error = mistakes(|ns| {
        ns.add(Deployment::new("web").image("one"));
        ns.add(Deployment::new("web").image("two"));
        Ok(())
    })
    .await;
    let file = file!();
    assert!(
        error.contains("declared twice")
            && error.contains(&format!("{file}:{first}:12"))
            && error.contains(&format!("{file}:{}:12", first + 1)),
        "{error}"
    );
}

/// A stack deployed before workloads were built from handlers had each
/// workload's object at `ID/Workload`. The workload names that ID as its
/// former one, so the next deploy moves it without the program saying so.
#[tokio::test]
async fn a_workload_claims_the_id_it_had_before_it_was_built_from_a_handler() -> Result<()> {
    let app = Stack::new("web").program(|cx| async move {
        let ns = Namespace::stage(&cx.scope("app"))?;
        ns.add(Deployment::new("web").image("web").port(80));
        ns.add(Job::new("migrate").handler(idle::<()>));
        Ok(())
    });
    let document = app.document(&Options::stage("dev")).await?;
    for (id, former) in [
        ("app/web", "app/web/Workload"),
        ("app/migrate", "app/migrate/Workload"),
    ] {
        assert_eq!(document.resource(id).unwrap().former, [former], "{id}");
    }
    Ok(())
}
