use std::fs;

use spelter::prelude::*;
use spelter::{Artifact, Options};

use super::WorkerScript;
use super::simulator::ACCOUNT;
use crate::Website;
use crate::worker::{Request, Response, Worker};

async fn report(app: spelter::App, stage: &str) -> spelter::Permissions {
    app.graph(&Options::stage(stage))
        .await
        .unwrap()
        .permissions()
}

fn refuses(permissions: &spelter::Permissions, name: &str, claim: &str) {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("spelter.lean");
    fs::write(
        &policy,
        format!("import Spelter\nopen Spelter\n\ntheorem {name} : {claim} := by decide\n"),
    )
    .unwrap();
    let error = permissions
        .check_theorems_with(&policy, |_| "install Lean".to_owned())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!(
            "{name}: Tactic `decide` proved that the proposition"
        )),
        "{error}"
    );
    assert!(!error.contains("may do anything"), "{error}");
}

fn bundle() -> (tempfile::TempDir, Artifact) {
    let code = tempfile::tempdir().unwrap();
    fs::write(code.path().join("index.js"), "export default {};").unwrap();
    let bundle = Artifact::from_path(code.path()).unwrap();
    (code, bundle)
}

#[tokio::test]
#[ignore = "runs Lean. Use scripts/check proof"]
async fn a_worker_script_on_workers_dev_is_public() {
    let (_code, bundle) = bundle();
    let app = Stack::new("web").program(move |cx| {
        let bundle = bundle.clone();
        async move {
            cx.add(
                WorkerScript::new("Script", ACCOUNT, "my-script", bundle, "2026-10-01")
                    .workers_dev_subdomain("team"),
            );
            Ok(())
        }
    });
    refuses(
        &report(app, "prod").await,
        "nothing_is_public",
        "stack.public = []",
    );
}

spelter::vars! {
    pub ShowDates: bool = true;
}

#[allow(dead_code)]
#[derive(spelter::Bindings)]
pub struct SiteDeps {
    show: spelter::Var<ShowDates>,
}

async fn site(_: &SiteDeps, _: Request) -> spelter::Result<Response> {
    Ok(Response::ok(""))
}

#[tokio::test]
#[ignore = "runs Lean. Use scripts/check proof"]
async fn a_website_on_a_preview_stage_is_public() {
    let site = Website::new("blog", "example.org", Worker::new("Site").handler(site))
        .preview_stages("team");
    refuses(
        &report(site.app(), "preview").await,
        "preview_is_private",
        "stack.public = []",
    );
}
