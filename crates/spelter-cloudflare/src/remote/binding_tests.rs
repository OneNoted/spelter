use std::fs;

use serde_json::{Value, json};
use spelter::prelude::*;
use spelter::{Artifact, Bindings, LocalState, MemoryState, Options};

use super::Cloudflare;
use super::simulator::{self, ACCOUNT};
use crate::analytics::{Blob, Dataset, Point, Write};
use crate::assets;
use crate::ratelimit::{self, Limit, Limiter, Period};
use crate::version;
use crate::worker::{Request, Response, Worker};

#[allow(dead_code)]
#[derive(spelter::Bindings)]
pub struct Deps {
    version: version::Metadata,
    logins: Limiter<Logins>,
    hits: Write<Hits>,
    files: assets::Files,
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

fn app(cloud: Cloudflare, dir: &std::path::Path) -> spelter::App {
    let public = directory(dir);
    Stack::new("web")
        .provide(cloud)
        .state(MemoryState::new())
        .program(move |cx| {
            let public = public.clone();
            async move {
                cx.add(Worker::new("Api").assets(public).handler(serve));
                Ok(())
            }
        })
}

async fn uploaded(dir: &std::path::Path) -> (String, Value) {
    let (server, account) = simulator::account().await;
    let app = app(Cloudflare::mock(server.uri()).account(ACCOUNT), dir);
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
    let public = directory(dir);
    let app = Stack::new("web").program(move |cx| {
        let public = public.clone();
        async move {
            cx.add(Worker::new("Api").assets(public).handler(serve));
            Ok(())
        }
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
    let prod = crate::analytics::dataset("web", "prod", "Hits");
    assert!(prod.starts_with("web_prod_Hits_"), "{prod}");
    assert_eq!(
        binding(&metadata, "HITS"),
        &json!({"name": "HITS", "type": "analytics_engine", "dataset": prod})
    );
    assert!(plan.contains(&prod), "{plan}");
    let config = written(dir.path()).await;
    assert_eq!(
        config["analytics_engine_datasets"],
        json!([{"binding": "HITS", "dataset": crate::analytics::dataset("web", "dev", "Hits")}])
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
    let name = crate::analytics::dataset("clash", "prod", "Hits");
    let said =
        |a, b| format!("the datasets {a} and {b} both take the dataset {name} in the stage prod");
    assert!(
        error.contains(&said(ours, theirs)) || error.contains(&said(theirs, ours)),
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
        [crate::analytics::Row {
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

fn site(dir: &std::path::Path) -> std::path::PathBuf {
    let public = dir.join("public");
    fs::create_dir_all(public.join("app")).unwrap();
    fs::write(public.join("index.html"), "<p>home</p>").unwrap();
    fs::write(public.join("app/main.js"), "export {}").unwrap();
    public
}

fn directory(dir: &std::path::Path) -> assets::Directory {
    assets::Directory::new(site(dir))
        .not_found(assets::NotFound::SinglePageApplication)
        .worker_first(["/api/*", "!/api/docs"])
}

#[tokio::test]
async fn assets_are_uploaded_with_the_worker_and_fetched_through_one_binding() {
    let dir = tempfile::tempdir().unwrap();
    let (server, account) = simulator::account().await;
    let cloud = Cloudflare::mock(server.uri()).account(ACCOUNT);
    let state = MemoryState::new();
    let public = directory(dir.path());
    let app = |cloud: Cloudflare| {
        let public = public.clone();
        Stack::new("web")
            .provide(cloud)
            .state(state.clone())
            .program(move |cx| {
                let public = public.clone();
                async move {
                    cx.add(Worker::new("Api").assets(public).handler(serve));
                    Ok(())
                }
            })
    };
    let options = Options::stage("prod");
    let module = module::<Deps>(dir.path());
    let deploy = async |cloud| {
        let app = app(cloud);
        crate::build::PREBUILT
            .scope(module.clone(), app.deploy(&options))
            .await
    };
    deploy(cloud.clone()).await.unwrap();
    {
        let account = account.lock().unwrap();
        let (name, script) = account.scripts.iter().next().unwrap();
        let metadata = script.uploaded();
        assert_eq!(
            metadata["assets"],
            json!({
                "jwt": format!("completed-{name}"),
                "config": {"not_found_handling": "single-page-application", "run_worker_first": ["/api/*", "!/api/docs"]},
            })
        );
        assert_eq!(
            binding(&metadata, "ASSETS"),
            &json!({"name": "ASSETS", "type": "assets"})
        );
        let files: Vec<&String> = script.assets.as_object().unwrap().keys().collect();
        assert_eq!(files, ["/app/main.js", "/index.html"]);
        let writes: Vec<&str> = account.writes.iter().map(String::as_str).collect();
        let at = |write: &str| {
            writes
                .iter()
                .position(|w| *w == write)
                .unwrap_or_else(|| panic!("{write} in {writes:?}"))
        };
        assert!(
            at("POST workers/workers")
                < at(&format!(
                    "POST workers/scripts/{name}/assets-upload-session"
                ))
        );
        assert!(at("POST workers/assets/upload") < at(&format!("PUT workers/scripts/{name}")));
    }
    let plan = crate::build::PREBUILT
        .scope(module.clone(), app(cloud.clone()).plan(&options))
        .await
        .unwrap();
    assert_eq!(plan.change("Api").unwrap().action, spelter::Action::Noop);
    fs::write(dir.path().join("public/index.html"), "<p>changed</p>").unwrap();
    let plan = crate::build::PREBUILT
        .scope(module.clone(), app(cloud.clone()).plan(&options))
        .await
        .unwrap();
    assert_eq!(plan.change("Api").unwrap().action, spelter::Action::Update);
    let writes = account.lock().unwrap().writes.len();
    deploy(cloud).await.unwrap();
    let account = account.lock().unwrap();
    assert!(
        !account.writes[writes..]
            .iter()
            .any(|w| w == "POST workers/workers")
    );
    assert!(
        account.writes[writes..]
            .iter()
            .any(|w| w == "POST workers/assets/upload")
    );
}

#[tokio::test]
async fn local_wrangler_serves_the_assets_with_the_same_handling() {
    let dir = tempfile::tempdir().unwrap();
    let config = written(dir.path()).await;
    assert_eq!(
        config["assets"],
        json!({
            "directory": std::path::absolute(dir.path().join("public")).unwrap(),
            "binding": "ASSETS",
            "not_found_handling": "single-page-application",
            "run_worker_first": ["/api/*", "!/api/docs"],
        })
    );
}

async fn refusal(program: impl Fn(&Scope) + Send + Sync + 'static) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (server, _) = simulator::account().await;
    let app = Stack::new("refused")
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(MemoryState::new())
        .program(move |cx| {
            program(&cx);
            async { Ok(()) }
        });
    let options = Options::stage("prod");
    let error = crate::build::PREBUILT
        .scope(module::<Deps>(dir.path()), app.plan(&options))
        .await;
    error.unwrap_err().to_string()
}

#[tokio::test]
async fn a_files_binding_needs_assets_and_the_rules_cloudflare_takes() {
    let none = refusal(|cx| {
        cx.add(Worker::new("Api").handler(serve));
    })
    .await;
    assert!(
        none.contains("the binding ASSETS fetches the Worker's static assets, and this Worker has none; give it a directory with .assets()"),
        "{none}"
    );
    let dir = tempfile::tempdir().unwrap();
    let public = site(dir.path());
    let rules = |rules: &'static [&'static str]| {
        let public = public.clone();
        refusal(move |cx| {
            let directory =
                assets::Directory::new(public.clone()).worker_first(rules.iter().copied());
            cx.add(Worker::new("Api").assets(directory).handler(serve));
        })
    };
    let relative = rules(&["api/*"]).await;
    assert!(
        relative
            .contains("the rule \"api/*\" for running the Worker first must start with / or !/"),
        "{relative}"
    );
    let excluded = rules(&["!/api/*"]).await;
    assert!(
        excluded
            .contains("the rules for running the Worker first need one that is not an exclusion"),
        "{excluded}"
    );
    fs::write(public.join("_headers"), "/*\n  X-Frame-Options: DENY").unwrap();
    let special = rules(&["/api/*"]).await;
    assert!(
        special.contains("refusing to publish special asset \"_headers\""),
        "{special}"
    );
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn files_from_a_directory_answer_a_native_test() {
    let dir = tempfile::tempdir().unwrap();
    let files = assets::Files::directory(site(dir.path()));
    let home = files.get("/").await.unwrap();
    assert_eq!(home.status(), 200);
    assert_eq!(home.headers()["content-type"], "text/html");
    assert_eq!(home.text_body().await.unwrap(), "<p>home</p>");
    let script = files
        .fetch(Request::get("https://example.com/app/main.js"))
        .await
        .unwrap();
    assert_eq!(script.headers()["content-type"], "text/javascript");
    for missing in ["/nothing", "/../public/index.html", "/app/../index.html"] {
        assert_eq!(files.get(missing).await.unwrap().status(), 404, "{missing}");
    }
    let head = Request::new(http::Method::HEAD, "/", "");
    let head = files.fetch(head).await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-type"], "text/html");
    assert_eq!(head.text_body().await.unwrap(), "");
    for (path, status) in [("/", 405), ("/nothing", 404)] {
        let post = Request::new(http::Method::POST, path, "body");
        assert_eq!(files.fetch(post).await.unwrap().status(), status, "{path}");
    }
}

#[tokio::test]
async fn a_worker_taken_while_its_assets_upload_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let (server, account) = simulator::account().await;
    account.lock().unwrap().taken_during_asset_upload = true;
    let app = app(Cloudflare::mock(server.uri()).account(ACCOUNT), dir.path());
    let options = Options::stage("prod");
    let deploy = app.deploy(&options);
    let error = crate::build::PREBUILT
        .scope(module::<Deps>(dir.path()), deploy)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("without its Spelter ownership tag"),
        "{error}"
    );
    let account = account.lock().unwrap();
    let writes = &account.writes;
    assert!(
        writes.iter().any(|w| w == "POST workers/assets/upload"),
        "{writes:?}"
    );
    assert!(
        !writes.iter().any(|w| w.starts_with("PUT workers/scripts/")),
        "{writes:?}"
    );
    let tags = &account.scripts.values().next().unwrap().metadata["tags"];
    assert_eq!(tags, &json!(["someone-else"]));
}

#[tokio::test]
async fn a_file_changed_since_the_plan_is_refused_before_anything_is_written() {
    use spelter::Provider;
    for changed in ["public/index.html", "module/index.js"] {
        let dir = tempfile::tempdir().unwrap();
        let mut props: crate::worker::WorkerProps = serde_json::from_value(json!({
            "module": module::<Deps>(dir.path()),
            "compatibility_date": "2026-10-01",
            "events": ["fetch"],
            "assets": Artifact::from_path(site(dir.path())).unwrap(),
        }))
        .unwrap();
        props.asset_handling = Some(Default::default());
        fs::write(dir.path().join(changed), "changed").unwrap();
        let (server, account) = simulator::account().await;
        let cloud = Cloudflare::mock(server.uri()).account(ACCOUNT);
        let (given, changes) = (Default::default(), spelter::Changes::default());
        let apply = spelter::Apply {
            adopting: false,
            unfinished: false,
            protected: false,
            identity: spelter::Identity {
                stack: "web",
                stage: "prod",
                id: "Api",
                instance: "aaaaaaaaaaaa",
                naming_id: None,
            },
            props: &props,
            secrets: &(),
            given: &given,
            prior: None,
            attrs: None,
            expected: None,
            changes: &changes,
        };
        let error = <Cloudflare as Provider<Worker<()>>>::apply(&cloud, apply).await;
        let error = error.unwrap_err().to_string();
        assert!(
            error.contains("artifact changed since it was pinned"),
            "{changed}: {error}"
        );
        assert_eq!(
            account.lock().unwrap().writes,
            Vec::<String>::new(),
            "{changed}"
        );
    }
}
