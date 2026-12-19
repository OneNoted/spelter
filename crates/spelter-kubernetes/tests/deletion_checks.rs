use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use spelter::{MemoryState, Options, ResourceExt, Result, Stack};
use spelter_kubernetes::{Bundle, Kubernetes, Namespace};

fn context() -> String {
    let context = std::env::var("SPELTER_TEST_CLUSTER").expect("SPELTER_TEST_CLUSTER");
    assert!(context.starts_with("kind-spelter-"));
    context
}

fn operator(tag: &str, widgets: usize, data: &str) -> Vec<Value> {
    let group = format!("{tag}.wait.example");
    let mut objects = vec![
        json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
            "metadata":{"name":format!("widgets.{group}")},
            "spec":{"group":group,"scope":"Namespaced",
                "names":{"plural":"widgets","singular":"widget","kind":"Widget"},
                "versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":
                    {"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}}),
        json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"settings"},"data":{"a":data}}),
        json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"operator"},
            "spec":{"replicas":1,"selector":{"matchLabels":{"app":"operator"}},
                "template":{"metadata":{"labels":{"app":"operator"}},"spec":{"terminationGracePeriodSeconds":0,
                    "containers":[{"name":"c","image":"docker.io/library/alpine:3.23",
                        "command":["sh","-c","trap 'exit 0' TERM; while :; do sleep 0.1; done"]}]}}}}),
    ];
    for i in 0..widgets {
        objects.push(json!({"apiVersion":format!("{group}/v1"),"kind":"Widget",
            "metadata":{"name":format!("w{i}")},"spec":{"size":1}}));
    }
    objects
}

fn operator_app(
    tag: &str,
    state: &MemoryState,
    widgets: Arc<AtomicUsize>,
    data: Arc<Mutex<String>>,
) -> spelter::App {
    let name = format!("{tag}-ns");
    let tag = tag.to_owned();
    Stack::new(tag.clone())
        .provide(Kubernetes::context(context()))
        .state(state.clone())
        .program(move |cx| {
            let (name, tag) = (name.clone(), tag.clone());
            let widgets = widgets.load(Ordering::Relaxed);
            let data = data.lock().unwrap().clone();
            async move {
                let ns = Namespace::dedicated(&cx, name)?.destroy();
                let mut objects = operator(&tag, widgets, &data);
                let definition = objects.remove(0);
                let declared: Vec<Value> = objects.split_off(2);
                for widget in declared {
                    let name = widget["metadata"]["name"].as_str().unwrap().to_owned();
                    ns.apply(&name, widget)?;
                }
                cx.add(
                    spelter_kubernetes::Object::new(
                        "widgets".to_owned(),
                        spelter_kubernetes::Manifest::new(definition)?,
                    )
                    .destroy(),
                );
                ns.install(Bundle::new("op", objects)?)?;
                Ok(())
            }
        })
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_young_definition_needs_no_wait_for_an_instance_that_owns_nothing() -> Result<()> {
    let app = operator_app(
        "alone",
        &MemoryState::new(),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(Mutex::new("one".into())),
    );
    let options = Options::stage("test");
    app.deploy(&options).await?;
    let mut widget = operator("alone", 1, "one").pop().unwrap();
    widget["metadata"]["namespace"] = json!("alone-ns");
    kubectl("apply", &widget);
    tokio::time::timeout(Duration::from_secs(30), app.destroy(&options))
        .await
        .expect("an instance without dependents should not delay deletion of its definition")?;
    assert!(app.plan_destroy(&options).await?.is_noop());
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_definition_and_its_declared_objects_can_go_after_discovery() -> Result<()> {
    let count = Arc::new(AtomicUsize::new(0));
    let state = MemoryState::new();
    let app = operator_app(
        "served",
        &state,
        count.clone(),
        Arc::new(Mutex::new("one".into())),
    );
    let options = Options::stage("test");
    app.deploy(&options).await?;
    count.store(2, Ordering::Relaxed);
    app.deploy(&options).await?;
    count.store(1, Ordering::Relaxed);
    tokio::time::timeout(Duration::from_secs(20), app.deploy(&options))
        .await
        .expect("a new custom resource without dependents should not wait for discovery")?;
    tokio::time::sleep(Duration::from_secs(66)).await;
    app.destroy(&options).await?;
    assert!(app.plan_destroy(&options).await?.is_noop());
    Ok(())
}

fn kubectl(verb: &str, input: &Value) {
    let mut child = std::process::Command::new("kubectl")
        .args(["--context", &context(), verb, "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(
        &mut child.stdin.take().unwrap(),
        input.to_string().as_bytes(),
    )
    .unwrap();
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn a_removal_beside_a_conversion_webhook_that_is_down() -> Result<()> {
    let schema =
        json!({"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}});
    let crd = |versions: Value, conversion: Value| {
        json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
        "metadata":{"name":"widgets.conv.review.example"},
        "spec":{"group":"conv.review.example","scope":"Namespaced",
            "names":{"plural":"widgets","singular":"widget","kind":"Widget"},
            "versions":versions,"conversion":conversion}})
    };
    let namespace = json!({"apiVersion":"v1","kind":"Namespace","metadata":{"name":"conv-a"}});
    let original = crd(
        json!([{"name":"v1","served":true,"storage":true,"schema":schema}]),
        json!({"strategy":"None"}),
    );
    kubectl("apply", &namespace);
    kubectl("apply", &original);
    std::thread::sleep(Duration::from_secs(3));
    kubectl(
        "apply",
        &json!({"apiVersion":"conv.review.example/v1","kind":"Widget","metadata":{"name":"w","namespace":"conv-a"}}),
    );
    kubectl(
        "apply",
        &crd(
            json!([{"name":"v1","served":true,"storage":true,"schema":schema},{"name":"v2","served":true,"storage":false,"schema":schema}]),
            json!({"strategy":"Webhook","webhook":{"conversionReviewVersions":["v1"],
            "clientConfig":{"service":{"namespace":"conv-a","name":"missing","path":"/convert","port":443}}}}),
        ),
    );
    let keep = Arc::new(AtomicUsize::new(1));
    let k = keep.clone();
    let app = Stack::new("conv")
        .provide(Kubernetes::context(context()))
        .state(MemoryState::new())
        .program(move |cx| {
            let n = k.load(Ordering::Relaxed);
            async move {
                let ns = Namespace::existing(&cx, "conv-a".to_owned());
                if n > 0 {
                    ns.apply("page", json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"page"},"data":{"a":"b"}}))?;
                }
                Ok(())
            }
        });
    let options = Options::stage("test");
    app.deploy(&options).await?;
    keep.store(0, Ordering::Relaxed);

    let plan = tokio::time::timeout(Duration::from_secs(20), app.plan(&options))
        .await
        .expect("a broken conversion webhook blocked the plan")?;
    let text = plan.render(false);
    assert!(
        text.contains("Widget objects (widgets.conv.review.example) in namespace conv-a")
            && text.contains("conversion webhook")
            && text.contains("stays"),
        "{text}"
    );
    tokio::time::timeout(Duration::from_secs(30), app.deploy(&options))
        .await
        .expect("a broken conversion webhook blocked removal")?;
    kubectl("apply", &original);
    kubectl("delete", &original);
    kubectl("delete", &namespace);
    Ok(())
}
