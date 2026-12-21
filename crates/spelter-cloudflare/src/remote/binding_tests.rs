use std::fs;

use serde_json::{Value, json};
use spelter::prelude::*;
use spelter::{Artifact, Bindings, LocalState, MemoryState, Options};

use super::Cloudflare;
use super::simulator::{self, ACCOUNT};
use crate::analytics::{self, Blob, Dataset, Point, Write};
use crate::ratelimit::{self, Limit, Limiter, Period};
use crate::version;
use crate::worker::{Request, Response, Worker};

#[allow(dead_code)]
#[derive(spelter::Bindings)]
pub struct Deps {
    version: version::Metadata,
    logins: Limiter<Logins>,
    hits: Write<Hits>,
}

pub struct Hits;

impl Dataset for Hits {
    type Point = Hit;
}

pub struct Hit {
    country: String,
    paths: Vec<String>,
    doubles: Vec<f64>,
}

impl Point for Hit {
    fn index(&self) -> Option<&str> {
        Some(&self.country)
    }
    fn blobs(&self) -> Vec<Blob<'_>> {
        self.paths.iter().map(|path| path.as_str().into()).collect()
    }
    fn doubles(&self) -> Vec<f64> {
        self.doubles.clone()
    }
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

#[tokio::test]
async fn an_analytics_dataset_is_named_for_its_stage_and_type() {
    let dir = tempfile::tempdir().unwrap();
    let (plan, metadata) = uploaded(dir.path()).await;
    assert_eq!(
        binding(&metadata, "HITS"),
        &json!({"name": "HITS", "type": "analytics_engine", "dataset": "web_prod_Hits"})
    );
    assert!(plan.contains("web_prod_Hits"), "{plan}");
    let config = written(dir.path()).await;
    assert_eq!(
        config["analytics_engine_datasets"],
        json!([{"binding": "HITS", "dataset": "web_dev_Hits"}])
    );
}

mod elsewhere {
    pub struct Hits;

    impl crate::analytics::Dataset for Hits {
        type Point = super::Hit;
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct Deps {
        hits: crate::analytics::Write<Hits>,
    }

    pub async fn serve(
        _: &Deps,
        _: crate::worker::Request,
    ) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(""))
    }
}

#[tokio::test]
async fn two_datasets_of_one_name_in_a_stage_are_refused() {
    let (server, _) = simulator::account().await;
    let app = Stack::new("clash")
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.add(Worker::new("Api").handler(serve));
            cx.add(Worker::new("Other").handler(elsewhere::serve));
            Ok(())
        });
    let error = app
        .plan(&Options::stage("prod"))
        .await
        .unwrap_err()
        .to_string();
    let ours = std::any::type_name::<Hits>();
    let theirs = std::any::type_name::<elsewhere::Hits>();
    assert!(
        error.contains(&format!("the datasets {ours} and {theirs} both take the dataset clash_prod_Hits in the stage prod"))
            || error.contains(&format!("the datasets {theirs} and {ours} both take the dataset clash_prod_Hits in the stage prod")),
        "{error}"
    );
}

#[cfg(feature = "testing")]
#[test]
fn a_recording_dataset_keeps_each_point_and_refuses_what_cloudflare_would() {
    let hits = Write::<Hits>::recording();
    let hit = |country: &str, path: &str| Hit {
        country: country.into(),
        paths: vec![path.into()],
        doubles: vec![1.5],
    };
    hits.write(&hit("SE", "/")).unwrap();
    assert_eq!(
        hits.written(),
        [analytics::Row {
            index: Some("SE".into()),
            blobs: vec![b"/".to_vec()],
            doubles: vec![1.5],
        }]
    );
    let refused = |point: Hit| hits.write(&point).unwrap_err().to_string();
    assert_eq!(
        refused(hit(&"x".repeat(97), "/")),
        "Analytics Engine refuses this point: an index is at most 96 bytes"
    );
    assert_eq!(
        refused(hit("SE", &"x".repeat(16_001))),
        "Analytics Engine refuses this point: the blobs of a point are at most 16000 bytes in all"
    );
    assert_eq!(
        refused(Hit {
            doubles: vec![0.0; 21],
            ..hit("SE", "/")
        }),
        "Analytics Engine refuses this point: a point has at most 20 doubles"
    );
    assert_eq!(
        refused(Hit {
            paths: vec![String::new(); 21],
            ..hit("SE", "/")
        }),
        "Analytics Engine refuses this point: a point has at most 20 blobs"
    );
    assert!(
        hits.write(&hit(&"x".repeat(96), &"x".repeat(16_000)))
            .is_ok()
    );
    assert_eq!(hits.written().len(), 2);
}
