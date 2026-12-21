use std::fs;

use serde_json::{Value, json};
use spelter::prelude::*;
use spelter::{Artifact, Bindings, LocalState, MemoryState, Options};

use super::Cloudflare;
use super::simulator::{self, ACCOUNT};
use crate::ratelimit::{self, Limit, Limiter, Period};
use crate::version;
use crate::worker::{Request, Response, Worker};

#[allow(dead_code)]
#[derive(spelter::Bindings)]
pub struct Deps {
    version: version::Metadata,
    logins: Limiter<Logins>,
}

pub struct Logins;

impl Limit for Logins {
    const LIMIT: u32 = 2;
    const PERIOD: Period = Period::TenSeconds;
}

async fn serve(_: &Deps, _: Request) -> spelter::Result<Response> {
    Ok(Response::ok(""))
}

fn module<B: Bindings<Worker>>(dir: &std::path::Path) -> Artifact {
    let module = dir.join("module");
    fs::create_dir_all(&module).unwrap();
    fs::write(module.join("index.js"), "export default {}").unwrap();
    fs::write(
        module.join("index_bg.wasm"),
        crate::build::evidence(&B::CONTRACT),
    )
    .unwrap();
    Artifact::from_path(&module).unwrap()
}

fn app(cloud: Cloudflare) -> spelter::App {
    Stack::new("web")
        .provide(cloud)
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.add(Worker::new("Api").handler(serve));
            Ok(())
        })
}

async fn uploaded(dir: &std::path::Path) -> (String, Value) {
    let (server, account) = simulator::account().await;
    let app = app(Cloudflare::mock(server.uri()).account(ACCOUNT));
    let options = Options::stage("prod");
    let module = module::<Deps>(dir);
    let plan = crate::build::PREBUILT
        .scope(module.clone(), app.plan(&options))
        .await
        .unwrap();
    crate::build::PREBUILT
        .scope(module, app.deploy(&options))
        .await
        .unwrap();
    let account = account.lock().unwrap();
    let script = account.scripts.values().next().unwrap();
    (plan.render(false), script.uploaded())
}

async fn written(dir: &std::path::Path) -> Value {
    let store = LocalState::new(dir.join("state"));
    let app = Stack::new("web").program(|cx| async move {
        cx.add(Worker::new("Api").handler(serve));
        Ok(())
    });
    let deployment = crate::local::ROOT
        .scope(
            dir.to_path_buf(),
            crate::build::PREBUILT.scope(
                module::<Deps>(dir),
                app.deploy_dev("dev", Cloudflare::local(), &store),
            ),
        )
        .await
        .unwrap();
    let workers = deployment.resources_of::<Worker<()>>().unwrap();
    let path = workers["Api"].config.clone().unwrap();
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn binding<'a>(metadata: &'a Value, name: &str) -> &'a Value {
    let bindings = metadata["bindings"].as_array().unwrap();
    bindings.iter().find(|b| b["name"] == name).unwrap()
}

#[tokio::test]
async fn version_metadata_is_one_binding_that_reaches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (plan, metadata) = uploaded(dir.path()).await;
    assert_eq!(
        binding(&metadata, "VERSION"),
        &json!({"name": "VERSION", "type": "version_metadata"})
    );
    assert!(plan.contains("version_metadata"), "{plan}");
    let config = written(dir.path()).await;
    assert_eq!(config["version_metadata"], json!({"binding": "VERSION"}));
}

#[test]
fn a_test_gives_version_metadata_its_own_values() {
    let metadata = version::Metadata::new("3a9e", "", "2026-12-21T10:00:00Z");
    assert_eq!(metadata.id(), "3a9e");
    assert_eq!(metadata.tag(), None);
    assert_eq!(version::Metadata::new("3a9e", "v2", "").tag(), Some("v2"));
    assert_eq!(metadata.timestamp(), "2026-12-21T10:00:00Z");
}

#[tokio::test]
async fn a_rate_limiter_counts_in_a_namespace_of_its_stage_and_type() {
    let dir = tempfile::tempdir().unwrap();
    let (plan, metadata) = uploaded(dir.path()).await;
    let path = std::any::type_name::<Logins>();
    let prod = ratelimit::namespace("web", "prod", path).to_string();
    let simple = json!({"limit": 2, "period": 10});
    assert_eq!(
        binding(&metadata, "LOGINS"),
        &json!({"name": "LOGINS", "type": "ratelimit", "namespace_id": prod, "simple": simple})
    );
    assert!(
        plan.contains(&format!("\"namespace_id\":\"{prod}\"")),
        "{plan}"
    );
    let config = written(dir.path()).await;
    let dev = ratelimit::namespace("web", "dev", path).to_string();
    assert_ne!(dev, prod);
    assert_eq!(
        config["ratelimits"],
        json!([{"name": "LOGINS", "namespace_id": dev, "simple": simple}])
    );
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_rate_limiter_in_memory_lets_the_limit_pass_in_each_window() {
    let window = || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        now.unwrap().as_secs() / 10
    };
    loop {
        let started = window();
        let limiter = Limiter::<Logins>::memory();
        let mut passed = Vec::new();
        for key in ["a", "a", "a", "b", "a"] {
            passed.push(limiter.allows(key).await.unwrap());
        }
        if window() == started {
            assert_eq!(passed, [true, true, false, true, false]);
            return;
        }
    }
}
