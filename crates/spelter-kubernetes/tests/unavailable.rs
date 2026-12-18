//! An aggregated API whose service is not available, against a real
//! cluster. It is its own test binary, run after the others: while the API
//! service is down, every plan that deletes a namespaced object on the
//! cluster could not look into what it serves.

use std::process::Command;

use serde_json::json;
use spelter::{MemoryState, Options, Result, Stack};
use spelter_kubernetes::{Kubernetes, Namespace};

fn context() -> String {
    let context = std::env::var("SPELTER_TEST_CLUSTER").expect("scripts/check kubernetes");
    assert!(context.starts_with("kind-spelter-"));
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

/// An API service, deleted when this goes.
struct Down(String);

impl Drop for Down {
    fn drop(&mut self) {
        let _ = Command::new("kubectl")
            .args(["--context", &context(), "delete", "apiservice"])
            .args([&self.0, "--ignore-not-found"])
            .output();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..240 {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    panic!("timed out waiting for {what}");
}

/// Finding 4. With an API service unavailable, discovery of its group is
/// stale, and what it serves in a namespace could not be looked into: a
/// destroy of the stage is refused without the program's word, saying
/// what and why, and names it with the word. Once the service is back,
/// nothing is said of it.
#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn what_an_unavailable_api_serves_could_not_be_looked_into() -> Result<()> {
    let ns = format!("unavailable-{}", std::process::id());
    let group = format!("{ns}.spelter.test");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |destroy: bool| {
        let name = ns.clone();
        Stack::new("unavailable")
            .provide(Kubernetes::context(context()))
            .state(state.clone())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    let ns = Namespace::dedicated(&cx, name)?;
                    let ns = if destroy { ns.destroy() } else { ns };
                    ns.config_map("page", [("a", "b")])?;
                    Ok(())
                }
            })
    };
    app(false).deploy(&options).await?;
    let service = format!("v1.{group}");
    let file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(
        &file,
        &json!({"apiVersion":"apiregistration.k8s.io/v1","kind":"APIService",
            "metadata":{"name":service},
            "spec":{"group":group,"version":"v1","groupPriorityMinimum":1000,"versionPriority":15,
                "insecureSkipTLSVerify":true,
                "service":{"name":"nothing","namespace":"default","port":443}}}),
    )?;
    kubectl(&["create", "-f", file.path().to_str().unwrap()]);
    // Taken away however the test ends: while it is down, every plan on
    // the cluster could not look into it.
    let down = Down(service.clone());
    wait_for("the API service to be unavailable", || {
        kubectl(&[
            "get",
            "apiservice",
            &service,
            "-o",
            "jsonpath={.status.conditions[?(@.type=='Available')].status}",
        ]) == "False"
    });
    let unseen = format!(
        "what could not be looked into: the objects of API {group}/v1 (its API service is not available, so its discovery is stale)"
    );
    {
        let error = app(false)
            .plan_destroy(&options)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(&format!(
                "Namespace: this plan deletes core/Namespace/-/{ns}, which takes with it {unseen}"
            )),
            "{error}"
        );
        assert!(app(false).destroy(&options).await.is_err());
        assert!(!kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty());
        app(true).deploy(&options).await?;
        let shown = app(true).plan_destroy(&options).await?.render(false);
        assert!(
            shown.contains(&format!("this also deletes {unseen}")),
            "{shown}"
        );
    }
    drop(down);
    wait_for("discovery to drop the group", || {
        !kubectl(&["api-versions"]).contains(&group)
    });
    let shown = app(true).plan_destroy(&options).await?.render(false);
    assert!(!shown.contains("could not be looked into"), "{shown}");
    app(true).destroy(&options).await?;
    wait_for("the namespace to go", || {
        kubectl(&["get", "namespace", &ns, "--ignore-not-found"]).is_empty()
    });
    Ok(())
}
