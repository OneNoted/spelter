//! What a plan and an apply cost with many definitions installed and a
//! namespace of a few hundred objects. Review probe; prints numbers.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use spelter::{MemoryState, Options, Result, Stack};
use spelter_kubernetes::{Kubernetes, Namespace};

fn context() -> String {
    let context = std::env::var("SPELTER_TEST_CLUSTER").expect("SPELTER_TEST_CLUSTER");
    assert!(context.starts_with("kind-spelter-"));
    context
}

fn kubectl_stdin(args: &[&str], input: &str) {
    let mut child = Command::new("kubectl")
        .arg("--context")
        .arg(context())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

fn kubectl(args: &[&str]) {
    let status = Command::new("kubectl")
        .arg("--context")
        .arg(context())
        .args(args)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{args:?}");
}

fn median(mut values: Vec<(u64, Duration)>) -> (u64, Duration) {
    values.sort_by_key(|v| v.1);
    values[values.len() / 2]
}

async fn measure(label: &str, definitions: usize, loose: usize) -> Result<()> {
    let ns = format!("cost-{label}");
    let group = |i: usize| format!("d{i}.{label}.cost.example");
    if definitions > 0 {
        let mut docs = String::new();
        for i in 0..definitions {
            docs.push_str(&format!("---\n{}\n", json!({"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
                "metadata":{"name":format!("widgets.{}", group(i)),"labels":{"cost":label}},
                "spec":{"group":group(i),"scope":"Namespaced","names":{"plural":"widgets","singular":"widget","kind":"Widget"},
                    "versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":
                        {"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}})));
        }
        kubectl_stdin(&["apply", "-f", "-"], &docs);
        kubectl(&[
            "wait",
            "--for=condition=Established",
            "crd",
            "-l",
            &format!("cost={label}"),
            "--timeout=120s",
        ]);
        std::thread::sleep(Duration::from_secs(5));
    }
    let declared = Arc::new(AtomicUsize::new(20));
    let kubernetes = Kubernetes::context(context());
    let name = ns.clone();
    let count = declared.clone();
    let app = Stack::new(format!("cost{label}"))
        .provide(kubernetes.clone())
        .state(MemoryState::new())
        .program(move |cx| {
            let name = name.clone();
            let count = count.load(Ordering::Relaxed);
            async move {
                let ns = Namespace::dedicated(&cx, name)?.destroy();
                ns.config_map("page", [("a", "b")])?;
                for index in 0..count {
                    ns.config_map(&format!("cm{index}"), [("a", "b")])?;
                }
                Ok(())
            }
        });
    let options = Options::stage("test");
    app.deploy(&options).await?;
    // Objects made by hand in the namespace: ConfigMaps, Secrets, and a
    // Widget of every definition.
    let mut docs = String::new();
    for i in 0..loose {
        let kind = if i % 2 == 0 { "ConfigMap" } else { "Secret" };
        docs.push_str(&format!(
            "---\n{}\n",
            json!({"apiVersion":"v1","kind":kind,
            "metadata":{"name":format!("loose{i}"),"namespace":ns},"data":{}})
        ));
    }
    for i in 0..definitions {
        docs.push_str(&format!(
            "---\n{}\n",
            json!({"apiVersion":format!("{}/v1", group(i)),"kind":"Widget",
            "metadata":{"name":"w","namespace":ns}})
        ));
    }
    if !docs.is_empty() {
        kubectl_stdin(&["create", "-f", "-"], &docs);
    }
    // Warm the session.
    app.plan(&options).await?;
    let mut plans = Vec::new();
    let mut applies = Vec::new();
    for _ in 0..3 {
        declared.store(0, Ordering::Relaxed);
        let mut round = Vec::new();
        for _ in 0..3 {
            let before = kubernetes.requests().await?;
            let started = Instant::now();
            app.plan(&options).await?;
            round.push((kubernetes.requests().await? - before, started.elapsed()));
        }
        plans.push(median(round));
        let before = kubernetes.requests().await?;
        let started = Instant::now();
        app.deploy(&options).await?;
        applies.push((kubernetes.requests().await? - before, started.elapsed()));
        declared.store(20, Ordering::Relaxed);
        app.deploy(&options).await?;
    }
    let (plan, apply) = (median(plans), median(applies));
    let before = kubernetes.requests().await?;
    let started = Instant::now();
    app.plan_destroy(&options).await?;
    let destroy_plan = (kubernetes.requests().await? - before, started.elapsed());
    let before = kubernetes.requests().await?;
    let started = Instant::now();
    app.destroy(&options).await?;
    let destroy = (kubernetes.requests().await? - before, started.elapsed());
    println!(
        "COST {label}: {definitions} definitions, {loose} objects made by hand + {definitions} widgets in the namespace; \
         plan removing 20 ConfigMaps: {} requests, {:?}; deploy (plan and apply) of it: {} requests, {:?}; \
         destroy plan: {} requests, {:?}; destroy: {} requests, {:?}",
        plan.0, plan.1, apply.0, apply.1, destroy_plan.0, destroy_plan.1, destroy.0, destroy.1
    );
    if definitions > 0 {
        kubectl(&[
            "delete",
            "crd",
            "-l",
            &format!("cost={label}"),
            "--wait=false",
        ]);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "review probe"]
async fn cost_with_many_definitions_and_objects() -> Result<()> {
    measure("small", 0, 0).await?;
    measure("large", 50, 300).await?;
    Ok(())
}
