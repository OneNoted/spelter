//! Workers deployed through the API, against the simulated account:
//! several in one stack, a schedule, and a domain below a zone's apex.

use std::fs;

use spelter::prelude::*;
use spelter::{Action, Artifact, MemoryState, Options};

use super::Cloudflare;
use super::simulator::{self, ACCOUNT};
use crate::cron::Tick;
use crate::worker::{self as worker, Request, Response, Worker};

async fn tick(_: &(), _: Tick) -> worker::Result<()> {
    Ok(())
}

async fn serve(_: &(), _: Request) -> worker::Result<Response> {
    Ok(Response::ok("site"))
}

fn module() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("index.js"),
        "import * as b from './bindings.js';",
    )
    .unwrap();
    fs::write(dir.path().join("bindings.js"), "export function fetch() {}").unwrap();
    fs::write(dir.path().join("index_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
    dir
}

#[tokio::test]
async fn several_workers_a_schedule_and_a_domain_below_the_apex() {
    let (server, account) = simulator::account().await;
    {
        let mut account = account.lock().unwrap();
        account.subdomain = Some("team".into());
        account.zones.insert("z".repeat(32), "example.com".into());
    }
    let state = MemoryState::new();
    let dir = module();
    let prebuilt = Artifact::from_path(dir.path()).unwrap();
    let app = |schedule: &'static str| {
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(Worker::new("Tidy").handler(tick).cron(schedule));
                let site = cx.add(
                    Worker::new("Site")
                        .handler(serve)
                        .domain("api.app.example.com"),
                );
                Ok(outputs! { site: site.name })
            })
    };
    let options = Options::stage("prod");
    let plan = crate::build::PREBUILT
        .scope(prebuilt.clone(), app("0 * * * *").plan(&options))
        .await
        .unwrap();
    assert_eq!(plan.change("SiteDomain").unwrap().action, Action::Create);
    let deployed = crate::build::PREBUILT
        .scope(prebuilt.clone(), app("0 * * * *").deploy(&options))
        .await
        .unwrap();
    let site: String = deployed.output("site").unwrap();
    {
        let account = account.lock().unwrap();
        let tidy = account
            .scripts
            .iter()
            .find(|(name, _)| name.contains("-tidy-"))
            .unwrap()
            .1;
        assert_eq!(tidy.schedules, ["0 * * * *"]);
        assert_eq!(tidy.modules.len(), 3);
        let (hostname, service, zone) = account.domains.values().next().unwrap();
        assert_eq!(
            (hostname.as_str(), service.as_str(), zone.as_str()),
            (
                "api.app.example.com",
                site.as_str(),
                "z".repeat(32).as_str()
            )
        );
    }
    assert!(
        crate::build::PREBUILT
            .scope(prebuilt.clone(), app("0 * * * *").plan(&options))
            .await
            .unwrap()
            .is_noop()
    );
    crate::build::PREBUILT
        .scope(prebuilt.clone(), app("*/5 * * * *").deploy(&options))
        .await
        .unwrap();
    {
        let account = account.lock().unwrap();
        let tidy = account
            .scripts
            .values()
            .find(|s| !s.schedules.is_empty())
            .unwrap();
        assert_eq!(tidy.schedules, ["*/5 * * * *"]);
    }
    crate::build::PREBUILT
        .scope(prebuilt.clone(), app("*/5 * * * *").destroy(&options))
        .await
        .unwrap();
    let account = account.lock().unwrap();
    assert!(account.scripts.is_empty() && account.domains.is_empty() && account.claims.is_empty());
}

mod every_binding {
    use super::*;
    use crate::{ai, d1, kv, queues, r2, secrets, vars, vectorize};

    crate::vars! {
        pub Greeting: String = "hello";
    }

    spelter::declare! {
        pub Notes: kv::Namespace = kv::Namespace::new("Notes");
        pub Jobs: queues::Queue<String> = queues::Queue::new("Jobs");
        pub Files: r2::Bucket = r2::Bucket::new("Files");
        pub Orders: d1::Database = d1::Database::new("Orders");
        pub Docs: vectorize::Index = vectorize::Index::new("Docs", 2u32, vectorize::Metric::Cosine);
        pub Help: ai::SearchInstance = ai::SearchInstance::new("Help", "help-center");
        pub Key: secrets::Secret = secrets::Secret::new("Key", "b".repeat(32), "stripe-key");
        pub Backend: Worker<()> = Worker::new("Backend").handler(serve);
    }

    // Only the upload is compared; no handler reads these grants.
    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct Everything {
        notes: kv::Store<Notes>,
        jobs: queues::Send<Jobs>,
        files: r2::Objects<Files>,
        orders: d1::Sql<Orders>,
        backend: worker::Service<Backend>,
        greeting: vars::Var<Greeting>,
        key: secrets::Value<Key>,
        ai: ai::Run,
        help: ai::Search<Help>,
        docs: vectorize::Vectors<Docs>,
    }

    async fn front(_: &Everything, _: Request) -> worker::Result<Response> {
        Ok(Response::ok(""))
    }

    /// The bindings of one Worker's upload, from Wrangler or from Spelter,
    /// in name order.
    fn bindings(metadata: &serde_json::Value) -> Vec<serde_json::Value> {
        let mut bindings = metadata["bindings"].as_array().unwrap().clone();
        bindings.sort_by_key(|b| b["name"].as_str().unwrap().to_owned());
        bindings
    }

    #[tokio::test]
    #[ignore = "compares a multipart upload with Wrangler. Use scripts/check edge"]
    async fn worker_upload_matches_wrangler_dry_run_for_every_binding() {
        use serde_json::json;
        use spelter::Bindings;

        let (server, account) = simulator::account().await;
        {
            let mut account = account.lock().unwrap();
            account.subdomain = Some("team".into());
            account.search_instances.push("help-center".into());
            account
                .secrets
                .insert("b".repeat(32), vec!["stripe-key".into()]);
        }
        let dir = module();
        fs::write(
            dir.path().join("index_bg.wasm"),
            crate::build::evidence(&<Everything as Bindings<Worker>>::CONTRACT),
        )
        .unwrap();
        let prebuilt = Artifact::from_path(dir.path()).unwrap();
        let app = Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(MemoryState::new())
            .program(|cx| async move {
                cx.lookup(Help);
                cx.lookup(Key);
                cx.add(Worker::new("Front").handler(front));
                Ok(())
            });
        crate::build::PREBUILT
            .scope(prebuilt, app.deploy(&Options::stage("prod")))
            .await
            .unwrap();
        let (front, ours, values) = {
            let account = account.lock().unwrap();
            let (front, script) = account
                .scripts
                .iter()
                .find(|(name, _)| name.contains("-front-"))
                .unwrap();
            let backend = account
                .scripts
                .keys()
                .find(|name| name.contains("-backend-"))
                .unwrap()
                .clone();
            let notes = account.kv.keys().next().unwrap().clone();
            let jobs = account.queues.values().next().unwrap().name.clone();
            let files = account.buckets.keys().next().unwrap().clone();
            let (orders, _) = account.user_databases().next().unwrap();
            let docs = account.indexes.keys().next().unwrap().clone();
            (
                front.clone(),
                script.metadata.clone(),
                json!({"backend": backend, "notes": notes, "jobs": jobs, "files": files, "orders": orders, "docs": docs}),
            )
        };

        // Let Wrangler translate an independent config into its wire format.
        // The dry run only packages a stub; it never deploys.
        let reference = tempfile::tempdir().unwrap();
        let path = reference.path();
        fs::write(path.join("index.js"), "export default {};").unwrap();
        let config = json!({
            "name": front, "main": "index.js", "compatibility_date": crate::worker::COMPATIBILITY_DATE,
            "vars": {"GREETING": "hello", "SPELTER_FUNCTION": "Front", "SPELTER_STAGE": "prod"},
            "kv_namespaces": [{"binding": "NOTES", "id": values["notes"]}],
            "queues": {"producers": [{"binding": "JOBS", "queue": values["jobs"]}]},
            "r2_buckets": [{"binding": "FILES", "bucket_name": values["files"]}],
            "d1_databases": [{"binding": "ORDERS", "database_id": values["orders"], "database_name": "orders"}],
            "services": [{"binding": "BACKEND", "service": values["backend"]}],
            "secrets_store_secrets": [{"binding": "KEY", "store_id": "b".repeat(32), "secret_name": "stripe-key"}],
            "ai": {"binding": "AI"},
            "ai_search": [{"binding": "HELP", "instance_name": "help-center"}],
            "vectorize": [{"binding": "DOCS", "index_name": values["docs"]}],
        });
        fs::write(path.join("wrangler.json"), config.to_string()).unwrap();
        let mut command = std::process::Command::new("wrangler");
        spelter::tool_environment(&mut command);
        let status = command
            .current_dir(path)
            .env("HOME", path)
            .env("USERPROFILE", path)
            .env("WRANGLER_SEND_METRICS", "false")
            .args(["deploy", "--dry-run", "--no-bundle", "--outfile", "upload"])
            .status()
            .unwrap();
        assert!(status.success());
        let body = fs::read(path.join("upload")).unwrap();
        let expected = String::from_utf8_lossy(&body)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|json| json.get("main_module").is_some())
            .expect("Wrangler's metadata");
        assert_eq!(bindings(&ours), bindings(&expected));
        for field in ["main_module", "compatibility_date"] {
            assert_eq!(ours[field], expected[field], "{field}");
        }
    }
}
