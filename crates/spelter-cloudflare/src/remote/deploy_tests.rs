use std::fs;

use spelter::prelude::*;
use spelter::{Action, Artifact, MemoryState, Options};

use super::Cloudflare;
use super::simulator::{self, ACCOUNT};
use crate::cron::Tick;
use crate::worker::{self as worker, Request, Response, Worker};

async fn tick(_: &(), _: Tick) -> spelter::Result<()> {
    Ok(())
}

async fn serve(_: &(), _: Request) -> spelter::Result<Response> {
    Ok(Response::ok("site"))
}

fn stack_with_key() -> Stack {
    Stack::new("web").state_key(spelter::Secret::new([7; 32]))
}

pub(super) fn module() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    simulator::write_module(dir.path(), b"\0asm\x01\0\0\0");
    dir
}

/// One that only Cloudflare refuses.
struct Unread(&'static str);

impl crate::cron::InUtc for Unread {
    fn text(self) -> String {
        self.0.to_owned()
    }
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
                cx.add(Worker::new("Tidy").handler(tick).cron(Unread(schedule)));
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
    let refused = crate::build::PREBUILT
        .scope(prebuilt.clone(), app("5 * * *").deploy(&options))
        .await
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("Cloudflare refused the schedules of this Worker: invalid cron string: 5 * * *. Its code is live, and its schedules stay as they were."),
        "{refused}"
    );
    crate::build::PREBUILT
        .scope(prebuilt.clone(), app("*/5 * * * *").destroy(&options))
        .await
        .unwrap();
    let account = account.lock().unwrap();
    assert!(account.scripts.is_empty() && account.domains.is_empty());
    assert!(account.databases.is_empty() && account.kv.is_empty());
}

async fn prebuilt<T>(future: impl std::future::Future<Output = T>) -> T {
    simulator::with_module(&[], future).await
}

mod every_binding {
    use super::*;
    use crate::{
        ai, analytics, assets, d1, flags, kv, mtls, private, queues, r2, ratelimit, secrets_store,
        vectorize, version, workflows,
    };

    pub struct Refund;

    impl workflows::Workflow for Refund {
        const NAME: &'static str = "Refund";
        type Given = ();
        type Params = ();
        type Output = ();
        async fn run(
            _: &(),
            _: workflows::Event<()>,
            _: &workflows::Step<Self>,
        ) -> spelter::Result<()> {
            Ok(())
        }
    }

    pub struct Ledger;

    #[crate::worker::entrypoint]
    impl crate::worker::Entrypoint for Ledger {
        const NAME: &'static str = "Ledger";
        type Given = ();

        #[call]
        async fn total(_: &()) -> spelter::Result<u64> {
            Ok(0)
        }
    }

    pub struct Visits;

    impl analytics::Dataset for Visits {
        type Point = Visit;
    }

    pub struct Visit;

    impl analytics::Point for Visit {}

    pub struct Signups;

    impl ratelimit::Limit for Signups {
        const LIMIT: u32 = 100;
        const PERIOD: ratelimit::Period = ratelimit::Period::Minute;
    }

    spelter::vars! {
        pub Greeting: String = "hello";
    }

    pub struct Token;

    impl spelter::SecretSource for Token {
        const NAME: &'static str = "SPELTER_EVERY_BINDING_TOKEN";

        fn read() -> spelter::Result<spelter::Secret<String>> {
            Ok(spelter::Secret::new(
                spelter::testing::SECRET_CANARY.to_owned(),
            ))
        }
    }

    spelter::declare! {
        pub Notes: kv::Namespace = kv::Namespace::new("Notes");
        pub Jobs: queues::Queue<String> = queues::Queue::new("Jobs");
        pub Files: r2::Bucket = r2::Bucket::new("Files");
        pub Orders: d1::Database = d1::Database::new("Orders");
        pub Docs: vectorize::Index = vectorize::Index::new("Docs", 2u32, vectorize::Metric::Cosine);
        pub Help: ai::SearchInstance = ai::SearchInstance::new("Help").name("help-center");
        pub Key: secrets_store::Secret = secrets_store::Secret::new("Key", "b".repeat(32), "stripe-key");
        pub Origin: mtls::Certificate = mtls::Certificate::new("Origin", "PEM");
        pub Flags: flags::App = flags::App::new("Flags");
        pub NewCheckout: flags::Flag<bool, Flags> = |cx: &Scope| flags::Flag::new(cx, "NewCheckout", false);
        pub Wiki: private::Service = private::Service::http("Wiki", "wiki.internal", "tunnel");
        pub Backend: Worker<()> = Worker::new("Backend").handler(serve).runs::<Refund>().answers::<Ledger>();
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct Everything {
        notes: kv::Store<Notes>,
        jobs: queues::Send<Jobs>,
        files: r2::Objects<Files>,
        orders: d1::Sql<Orders>,
        backend: worker::Service<Backend>,
        greeting: spelter::Var<Greeting>,
        token: spelter::SecretValue<Token>,
        key: secrets_store::Read<Key>,
        ai: ai::Run,
        help: ai::Search<Help>,
        docs: vectorize::Vectors<Docs>,
        version: version::Metadata,
        signups: ratelimit::Limiter<Signups>,
        visits: analytics::Write<Visits>,
        site: assets::Files,
        refunds: workflows::Workflows<Refund, workflows::On<Backend>>,
        ledger: worker::Calls<Ledger, worker::On<Backend>>,
        media: crate::media::Convert,
        loader: crate::loader::Load,
        images: crate::images::Edit,
        browser: crate::browser::Run,
        origin: mtls::Client<Origin>,
        wiki: private::Client<Wiki>,
        checkout: flags::Read<NewCheckout>,
    }

    async fn front(_: &Everything, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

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
            account.keep_search("help-center");
            account.keep_secret(&"b".repeat(32), "stripe-key");
        }
        let dir = module();
        fs::write(
            dir.path().join("index_bg.wasm"),
            crate::build::evidence(&<Everything as Bindings<Worker>>::CONTRACT),
        )
        .unwrap();
        let prebuilt = Artifact::from_path(dir.path()).unwrap();
        let build = prebuilt.digest.clone();
        let public = tempfile::tempdir().unwrap();
        fs::write(public.path().join("index.html"), "<p>home</p>").unwrap();
        let directory = public.path().to_path_buf();
        let app = stack_with_key()
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(MemoryState::new())
            .program(move |cx| {
                let directory = directory.clone();
                async move {
                    cx.lookup(Help);
                    cx.lookup(Key);
                    let front = Worker::new("Front").assets(directory).handler(front);
                    let front = front.compatibility_flags(["nodejs_compat"]);
                    cx.add(
                        front.placement(crate::worker::Placement::Region("aws:us-east-1".into())),
                    );
                    Ok(())
                }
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
            let (orders, _) = account.databases.iter().next().unwrap();
            let docs = account.indexes.keys().next().unwrap().clone();
            let origin = account.plain["mtls_certificates"][0]["id"].clone();
            let services = &account.plain["connectivity/directory/services"];
            let wiki = services[0]["service_id"].clone();
            let flags = account.plain["flagship/apps"][0]["id"].clone();
            (
                front.clone(),
                script.uploaded(),
                json!({"backend": backend, "notes": notes, "jobs": jobs, "files": files, "orders": orders, "docs": docs, "origin": origin, "wiki": wiki, "flags": flags}),
            )
        };

        let reference = tempfile::tempdir().unwrap();
        let path = reference.path();
        fs::write(path.join("index.js"), "export default {};").unwrap();
        let config = json!({
            "name": front, "main": "index.js", "compatibility_date": crate::worker::COMPATIBILITY_DATE,
            "placement": {"region": "aws:us-east-1"},
            "compatibility_flags": ["nodejs_compat"],
            "vars": {"GREETING": "hello", "SPELTER_BUILD": build, "SPELTER_FUNCTION": "Front", "SPELTER_STAGE": "prod", "WIKI_URL": "http://wiki.internal"},
            "vpc_services": [{"binding": "WIKI", "service_id": values["wiki"]}],
            "flagship": [{"binding": "FLAGS", "app_id": values["flags"]}],
            "kv_namespaces": [{"binding": "NOTES", "id": values["notes"]}],
            "queues": {"producers": [{"binding": "JOBS", "queue": values["jobs"]}]},
            "r2_buckets": [{"binding": "FILES", "bucket_name": values["files"]}],
            "d1_databases": [{"binding": "ORDERS", "database_id": values["orders"], "database_name": "orders"}],
            "services": [
                {"binding": "BACKEND", "service": values["backend"]},
                {"binding": "BACKEND_LEDGER", "service": values["backend"], "entrypoint": "Ledger"},
            ],
            "workflows": [{
                "binding": "BACKEND_REFUND",
                "name": format!("{}-refund", values["backend"].as_str().unwrap()),
                "class_name": "Refund",
                "script_name": values["backend"],
            }],
            "secrets_store_secrets": [{"binding": "KEY", "store_id": "b".repeat(32), "secret_name": "stripe-key"}],
            "mtls_certificates": [{"binding": "ORIGIN", "certificate_id": values["origin"]}],
            "ai": {"binding": "AI"},
            "ai_search": [{"binding": "HELP", "instance_name": "help-center"}],
            "vectorize": [{"binding": "DOCS", "index_name": values["docs"]}],
            "version_metadata": {"binding": "VERSION"},
            "media": {"binding": "MEDIA"},
            "worker_loaders": [{"binding": "LOADER"}],
            "images": {"binding": "IMAGES"},
            "browser": {"binding": "BROWSER"},
            "assets": {"directory": public.path(), "binding": "ASSETS"},
            "analytics_engine_datasets": [{
                "binding": "VISITS",
                "dataset": analytics::dataset("web", "prod", "Visits"),
            }],
            "ratelimits": [{
                "name": "SIGNUPS",
                "namespace_id": ratelimit::namespace("web", "prod", std::any::type_name::<Signups>()).to_string(),
                "simple": {"limit": 100, "period": 60},
            }],
        });
        fs::write(
            path.join("secrets.json"),
            json!({"TOKEN": spelter::testing::SECRET_CANARY}).to_string(),
        )
        .unwrap();
        let expected =
            super::super::tests::dry_run(path, &config, &["--secrets-file", "secrets.json"]);
        assert_eq!(bindings(&ours), bindings(&expected));
        for field in [
            "main_module",
            "compatibility_date",
            "placement",
            "compatibility_flags",
        ] {
            assert_eq!(ours[field], expected[field], "{field}");
        }
        // Wrangler keeps the secrets an upload leaves out.
        // https://developers.cloudflare.com/workers/configuration/secrets/#upload-secrets-alongside-code
        assert_eq!(
            expected["keep_bindings"],
            json!(["secret_text", "secret_key"])
        );
        assert!(ours.get("keep_bindings").is_none());
    }
}

mod placement {
    use super::*;
    use crate::worker::Placement;

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        placement: Option<Placement>,
    ) -> spelter::App {
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                let api = Worker::new("Api").handler(serve);
                cx.add(match placement.clone() {
                    Some(placement) => api.placement(placement),
                    None => api,
                });
                async { Ok(()) }
            })
    }

    #[tokio::test]
    async fn a_placement_is_planned_uploaded_and_taken_away_again() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let uploaded = || {
            let account = account.lock().unwrap();
            account.scripts.values().next().unwrap().metadata["placement"].clone()
        };
        let cases = [
            (
                Some(Placement::Smart),
                "+ placement: \"smart\"",
                serde_json::json!({"mode": "smart"}),
            ),
            (
                Some(Placement::Hostname("api.example.com".into())),
                "placement: \"smart\" → {\"hostname\":\"api.example.com\"}",
                serde_json::json!({"mode": "targeted", "hostname": "api.example.com"}),
            ),
            (
                Some(Placement::Host("db.example.com:5432".into())),
                "+ placement.host: \"db.example.com:5432\"",
                serde_json::json!({"mode": "targeted", "host": "db.example.com:5432"}),
            ),
            (
                None,
                "- placement: {\"host\":\"db.example.com:5432\"}",
                serde_json::Value::Null,
            ),
        ];
        for (placement, planned, sent) in cases {
            let app = || app(&server, &state, placement.clone());
            let plan = prebuilt(app().plan(&options)).await.unwrap().to_string();
            assert!(plan.contains(planned), "{plan}");
            prebuilt(app().deploy(&options)).await.unwrap();
            assert_eq!(uploaded(), sent);
            assert!(prebuilt(app().plan(&options)).await.unwrap().is_noop());
        }
    }

    #[tokio::test]
    async fn a_region_names_its_cloud_and_a_host_its_port() {
        let (server, _account) = simulator::account().await;
        let options = Options::stage("prod");
        let refusals = [
            (
                Placement::Region("us-east-1".into()),
                "the placement region \"us-east-1\" needs a cloud and a region: write aws:us-east-1, gcp:us-east4 or azure:eastus",
            ),
            (
                Placement::Host("db.example.com".into()),
                "the placement host \"db.example.com\" needs a port: write db.example.com:5432",
            ),
        ];
        for (placement, says) in refusals {
            let app = app(&server, &MemoryState::new(), Some(placement));
            let refused = prebuilt(app.plan(&options)).await.unwrap_err().to_string();
            assert!(refused.contains(says), "{refused}");
        }
    }
}

mod compatibility_flags {
    use super::*;

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        flags: &'static [&'static str],
    ) -> spelter::App {
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                let api = Worker::new("Api").handler(serve);
                let api = flags.iter().fold(api, |api, flag| {
                    api.compatibility_flags([*flag, "nodejs_compat"])
                });
                cx.add(api);
                async { Ok(()) }
            })
    }

    #[tokio::test]
    async fn flags_are_planned_and_uploaded_and_one_cloudflare_refuses_is_named() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let uploaded = || {
            let account = account.lock().unwrap();
            account.scripts.values().next().unwrap().metadata["compatibility_flags"].clone()
        };
        let plan = prebuilt(app(&server, &state, &["nodejs_compat"]).plan(&options)).await;
        let plan = plan.unwrap().to_string();
        assert!(
            plan.contains("compatibility_flags: [\"nodejs_compat\"]"),
            "{plan}"
        );
        prebuilt(app(&server, &state, &["nodejs_compat"]).deploy(&options))
            .await
            .unwrap();
        assert_eq!(uploaded(), serde_json::json!(["nodejs_compat"]));
        let refused = prebuilt(app(&server, &state, &["no_such_flag"]).deploy(&options))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("Cloudflare refused the compatibility flag no_such_flag of this Worker (code 10021): No such compatibility flag: no_such_flag"),
            "{refused}"
        );
        prebuilt(app(&server, &state, &[]).deploy(&options))
            .await
            .unwrap();
        assert!(uploaded().is_null());
    }
}

mod circle {
    use super::*;
    use crate::durable::{self, Objects, On, State};
    use crate::worker::Service;

    thread_local! {
        static LIMITS: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((10, 10)) };
    }

    spelter::declare! {
        pub Bills: crate::queues::Queue<String> = crate::queues::Queue::new("Bills");
        pub Api: Worker<ApiDeps> = Worker::new("Api").handler(api).cpu_ms(LIMITS.get().0);
        pub Billing: Worker<BillingDeps> = Worker::new("Billing").handler(bill).cpu_ms(LIMITS.get().1).handler(pay).hosts::<Account>().destroy();
    }

    type ApiDeps = Objects<Account, On<Billing>>;
    type BillingDeps = Service<Api>;

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn pay(_: &BillingDeps, _: crate::queues::Batch<Bills>) -> spelter::Result<()> {
        Ok(())
    }

    async fn bill(_: &BillingDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    pub struct Account;

    impl durable::Object for Account {
        const CLASS: &'static str = "Account";
        type Given = BillingDeps;

        async fn start(_: State, _: &BillingDeps) -> spelter::Result<Self> {
            Ok(Account)
        }

        async fn fetch(&self, _: &BillingDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }
    }

    pub struct Empty;

    impl durable::Object for Empty {
        const CLASS: &'static str = "Account";
        type Given = ();

        async fn start(_: State, _: &()) -> spelter::Result<Self> {
            Ok(Empty)
        }

        async fn fetch(&self, _: &(), _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }
    }

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        program: fn(&Scope),
    ) -> spelter::App {
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                program(&cx);
                async { Ok(()) }
            })
    }

    fn apart(cx: &Scope) {
        cx.add(Worker::new("Api").handler(serve));
        cx.add(
            Worker::new("Billing")
                .handler(serve)
                .hosts::<Empty>()
                .destroy(),
        );
    }

    fn together(cx: &Scope) {
        cx.add(Api);
        cx.add(Billing);
        cx.add(Bills);
    }

    #[tokio::test]
    async fn two_workers_that_need_each_other_are_made_and_go_together() {
        for apart_first in [false, true] {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let options = Options::stage("prod");
            if apart_first {
                prebuilt(app(&server, &state, apart).deploy(&options))
                    .await
                    .unwrap();
            }
            let app = app(&server, &state, together);
            let plan = prebuilt(app.plan(&options)).await.unwrap().to_string();
            let says = "goes up empty first, since Billing uses its name before it is there";
            assert_eq!(plan.contains(says), !apart_first, "{plan}");
            assert!(plan.matches("goes up empty").count() <= 1, "{plan}");
            prebuilt(app.deploy(&options)).await.unwrap();
            assert_eq!(account.lock().unwrap().empty, usize::from(!apart_first));
            assert!(prebuilt(app.plan(&options)).await.unwrap().is_noop());
            prebuilt(app.destroy(&options)).await.unwrap();
            let account = account.lock().unwrap();
            assert!(account.scripts.is_empty() && account.namespaces.is_empty());
        }
    }

    #[tokio::test]
    async fn a_deploy_that_stops_with_an_empty_worker_goes_on_and_never_empties_one_with_code() {
        for uploads in 0..3 {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let options = Options::stage("prod");
            let app = app(&server, &state, together);
            account.lock().unwrap().uploads_left = Some(uploads);
            prebuilt(app.deploy(&options)).await.unwrap_err();
            let names: Vec<String> = account.lock().unwrap().scripts.keys().cloned().collect();
            assert!(!names.is_empty(), "{uploads}");
            account.lock().unwrap().uploads_left = None;
            prebuilt(app.deploy(&options)).await.unwrap();
            {
                let account = account.lock().unwrap();
                assert!(names.iter().all(|name| account.scripts.contains_key(name)));
                assert_eq!((account.scripts.len(), account.empty), (2, 1), "{uploads}");
                let bound = |name: &str| {
                    let mut scripts = account.scripts.iter().filter(|(all, _)| all.contains(name));
                    let bindings = &scripts.next().unwrap().1.metadata["bindings"];
                    bindings
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|b| b["type"] != "plain_text")
                };
                assert!(bound("-api-") && bound("-billing-"), "{uploads}");
            }
            assert!(prebuilt(app.plan(&options)).await.unwrap().is_noop());
        }
    }

    #[tokio::test]
    async fn a_saved_plan_covers_the_empty_worker_too() {
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), together);
        let options = Options::stage("prod");
        let (_, saved) = prebuilt(app.save_plan(&options)).await.unwrap();
        account.lock().unwrap().uploads_left = Some(2);
        let applied = prebuilt(app.apply_saved(&saved, saved.digest(), false)).await;
        applied.unwrap_err();
        account.lock().unwrap().uploads_left = None;
        let applied = prebuilt(app.apply_saved(&saved, saved.digest(), false)).await;
        applied.unwrap();
        assert_eq!(account.lock().unwrap().empty, 1);
        assert!(prebuilt(app.plan(&options)).await.unwrap().is_noop());
    }

    #[tokio::test]
    async fn a_name_that_somebody_has_is_never_taken_for_an_empty_worker() {
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), together);
        account.lock().unwrap().taken = true;
        let refused = prebuilt(app.deploy(&Options::stage("prod"))).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("putting up Api empty: "), "{refused}");
        assert_eq!(account.lock().unwrap().empty, 0);
    }

    #[tokio::test]
    async fn an_empty_worker_is_refused_where_somebody_else_has_one() {
        let (server, account) = simulator::account().await;
        let cloud = Cloudflare::mock(server.uri()).account(ACCOUNT);
        let identity = spelter::Identity {
            stack: "web",
            stage: "prod",
            id: "Api",
            instance: "0123456789abcdef0123456789abcdef",
            naming_id: None,
        };
        let props = serde_json::json!({
            "module": {"path": "/nowhere", "digest": "0"},
            "compatibility_date": "2026-10-01",
        });
        let props = serde_json::from_value(props).unwrap();
        cloud.worker_stand_in(identity, &props).await.unwrap();
        cloud.worker_stand_in(identity, &props).await.unwrap();
        {
            let mut account = account.lock().unwrap();
            assert_eq!((account.scripts.len(), account.empty), (1, 1));
            let script = account.scripts.values_mut().next().unwrap();
            script.metadata["tags"] = serde_json::json!(["spelter-owner-somebody"]);
        }
        let refused = cloud.worker_stand_in(identity, &props).await.unwrap_err();
        let refused = refused.to_string();
        assert!(
            refused.contains("somebody else has a Worker of the name web-api-prod-"),
            "{refused}"
        );
        assert_eq!(account.lock().unwrap().empty, 1);
    }

    #[tokio::test]
    async fn a_worker_of_a_circle_stays_while_anything_else_uses_it() {
        let services =
            |name: &str| serde_json::json!([{"type": "service", "name": "O", "service": name}]);
        let objects = |name: &str| serde_json::json!([{"type": "durable_object_namespace", "name": "O", "script_name": name}]);
        for (uses, id) in [
            ("bindings", "-api-"),
            ("objects", "-billing-"),
            ("tail_consumers", "-api-"),
        ] {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let options = Options::stage("prod");
            for program in [apart, together] {
                let app = app(&server, &state, program);
                prebuilt(app.deploy(&options)).await.unwrap();
            }
            let used = {
                let mut account = account.lock().unwrap();
                let used = account
                    .scripts
                    .keys()
                    .find(|name| name.contains(id))
                    .unwrap()
                    .clone();
                let mut other = simulator::Script::default();
                match uses {
                    "bindings" => other.metadata["bindings"] = services(&used),
                    "objects" => other.metadata["bindings"] = objects(&used),
                    _ => other.metadata[uses] = serde_json::json!([{"service": &used}]),
                }
                account.scripts.insert("somebody-else".into(), other);
                used
            };
            let app = app(&server, &state, together);
            let refused = prebuilt(app.destroy(&options))
                .await
                .unwrap_err()
                .to_string();
            let member = if id == "-api-" { "Api" } else { "Billing" };
            let says = format!(
                "somebody-else still uses {member} ({used}), so Api and Billing both stay. Remove its binding and run this again"
            );
            assert_eq!(refused.matches(&says).count(), 1, "{refused}");
            assert!(refused.contains(": for the same reason as "), "{refused}");
            assert_eq!(account.lock().unwrap().scripts.len(), 3);
            account.lock().unwrap().scripts.remove("somebody-else");
            prebuilt(app.destroy(&options)).await.unwrap();
            assert!(account.lock().unwrap().scripts.is_empty());
        }
    }

    #[tokio::test]
    async fn after_a_refused_destroy_the_same_program_deploys_again() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        for program in [apart, together] {
            let app = app(&server, &state, program);
            prebuilt(app.deploy(&options)).await.unwrap();
        }
        {
            let mut account = account.lock().unwrap();
            let mut names = account.scripts.keys();
            let used = names.find(|name| name.contains("-api-")).unwrap().clone();
            let mut other = simulator::Script::default();
            other.metadata["bindings"] =
                serde_json::json!([{"type": "service", "name": "O", "service": used}]);
            account.scripts.insert("somebody-else".into(), other);
        }
        let app = app(&server, &state, together);
        prebuilt(app.destroy(&options)).await.unwrap_err();
        let plan = prebuilt(app.plan(&options)).await.unwrap().to_string();
        assert!(!plan.contains("goes up empty"), "{plan}");
        prebuilt(app.deploy(&options)).await.unwrap();
        assert_eq!(account.lock().unwrap().empty, 0);
        let rows = app.resources(&options).await.unwrap();
        assert!(
            rows.iter()
                .all(|row| row.status() == spelter_core::Status::Live)
        );
        assert!(prebuilt(app.plan(&options)).await.unwrap().is_noop());
        assert_eq!(account.lock().unwrap().scripts.len(), 3);
    }

    /// By a deploy with these limits, or by a repair, and how many stand in.
    #[tokio::test]
    async fn what_somebody_deleted_of_a_circle_comes_back_at_once() {
        type Case = (&'static [&'static str], Option<(u32, u32)>, usize);
        let cases: [Case; 7] = [
            (&["-api-"], None, 0),
            (&["-billing-"], None, 0),
            (&["-api-", "-billing-"], None, 1),
            (&["-api-"], Some((20, 10)), 0),
            (&["-billing-"], Some((10, 20)), 0),
            (&["-api-"], Some((20, 20)), 0),
            (&["-api-", "-billing-"], Some((20, 20)), 1),
        ];
        for (gone, limits, empty) in cases {
            LIMITS.set((10, 10));
            let (server, account) = simulator::account().await;
            let app = app(&server, &MemoryState::new(), together);
            let options = Options::stage("prod");
            prebuilt(app.deploy(&options)).await.unwrap();
            let kept: Vec<String> = {
                let mut account = account.lock().unwrap();
                account.empty = 0;
                let is_gone = |name: &str| gone.iter().any(|gone| name.contains(gone));
                account.scripts.retain(|name, _| !is_gone(name));
                account.namespaces.retain(|_, one| !is_gone(&one.script));
                account.consumers.retain(|_, one| !is_gone(&one.script));
                account.writes.clear();
                account.scripts.keys().cloned().collect()
            };
            LIMITS.set(limits.unwrap_or((10, 10)));
            match limits {
                Some(_) => {
                    let plan = prebuilt(app.plan(&options)).await.unwrap().to_string();
                    assert_eq!(plan.matches("goes up empty first").count(), empty, "{plan}");
                    prebuilt(app.deploy(&options)).await.unwrap();
                }
                None => {
                    let report = prebuilt(app.repair(&options)).await.unwrap();
                    for (id, name) in [("Api", "-api-"), ("Billing", "-billing-")] {
                        let is = match gone.contains(&name) {
                            true => spelter::Drift::Repaired,
                            false => spelter::Drift::Rewritten,
                        };
                        assert_eq!(report.resources[id], is, "{gone:?}");
                    }
                }
            }
            {
                let account = account.lock().unwrap();
                let case = format!("{gone:?} {limits:?}: {:?}", account.writes);
                assert_eq!((account.scripts.len(), account.empty), (2, empty), "{case}");
                let uploaded = |name: &String| {
                    let upload = format!("PUT workers/scripts/{name}");
                    account.writes.contains(&upload)
                };
                assert!(kept.iter().all(uploaded), "{case}");
                assert_eq!(account.stranded(), [""; 0], "{case}");
            }
            assert!(prebuilt(app.plan(&options)).await.unwrap().is_noop());
        }
    }

    thread_local! {
        static LIMIT: std::cell::Cell<u32> = const { std::cell::Cell::new(10) };
    }

    spelter::declare! {
        pub Back: Worker<()> = Worker::new("Back").handler(serve).cpu_ms(LIMIT.get());
        pub Front: Worker<Service<Back>> = Worker::new("Front").handler(front);
    }

    async fn front(_: &Service<Back>, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    fn line(cx: &Scope) {
        cx.add(Front);
        cx.add(Back);
    }

    /// Somebody deletes the Worker that another one calls.
    async fn without_back(
        limit: u32,
    ) -> (
        wiremock::MockServer,
        std::sync::Arc<std::sync::Mutex<simulator::Account>>,
        spelter::App,
        Options,
    ) {
        LIMIT.set(10);
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), line);
        let options = Options::stage("prod");
        prebuilt(app.deploy(&options)).await.unwrap();
        (account.lock().unwrap().scripts).retain(|name, _| !name.contains("-back-"));
        LIMIT.set(limit);
        (server, account, app, options)
    }

    #[tokio::test]
    async fn who_uses_a_worker_that_is_made_again_is_written_again() {
        let says =
            "is written again, since Back is made again and it is still tied to the one before";
        let (_server, account, app, options) = without_back(20).await;
        let plan = prebuilt(app.plan(&options)).await.unwrap().to_string();
        assert!(plan.contains(says), "{plan}");
        let alone = prebuilt(app.deploy(&options.clone().include("Back"))).await;
        let alone = alone.unwrap_err().to_string();
        assert!(
            alone.contains("cannot make Back again while Front, which has to be written again with it, is outside the selection"),
            "{alone}"
        );
        prebuilt(app.deploy(&options)).await.unwrap();
        assert_eq!(account.lock().unwrap().stranded(), [""; 0]);
        assert!(prebuilt(app.plan(&options)).await.unwrap().is_noop());

        let (_server, account, app, options) = without_back(10).await;
        let report = prebuilt(app.repair(&options)).await.unwrap();
        assert_eq!(report.resources["Back"], spelter::Drift::Repaired);
        assert_eq!(report.resources["Front"], spelter::Drift::Rewritten);
        assert_eq!(account.lock().unwrap().stranded(), [""; 0]);
        assert!(prebuilt(app.plan(&options)).await.unwrap().is_noop());
    }

    #[tokio::test]
    async fn a_stop_between_a_worker_made_again_and_its_user_is_made_up_for() {
        for (by, limit) in [("deploy", 20), ("repair", 10), ("a saved plan", 20)] {
            let (_server, account, app, options) = without_back(limit).await;
            let (_, saved) = prebuilt(app.save_plan(&options)).await.unwrap();
            account.lock().unwrap().uploads_left = Some(1);
            match by {
                "deploy" => drop(prebuilt(app.deploy(&options)).await.unwrap_err()),
                "repair" => drop(prebuilt(app.repair(&options)).await.unwrap_err()),
                _ => {
                    let applied = prebuilt(app.apply_saved(&saved, saved.digest(), false)).await;
                    applied.unwrap_err();
                }
            }
            assert_eq!(account.lock().unwrap().stranded().len(), 1, "{by}");
            account.lock().unwrap().uploads_left = None;
            let drift = prebuilt(app.drift(&options)).await.unwrap();
            assert_eq!(
                drift.resources["Front"],
                spelter::Drift::Interrupted,
                "{by}"
            );
            match by {
                "a saved plan" => {
                    let applied = prebuilt(app.apply_saved(&saved, saved.digest(), false)).await;
                    applied.unwrap();
                }
                _ => drop(prebuilt(app.deploy(&options)).await.unwrap()),
            }
            assert_eq!(account.lock().unwrap().stranded(), [""; 0], "{by}");
            assert!(prebuilt(app.plan(&options)).await.unwrap().is_noop());
        }
    }

    /// Somebody takes one of the Workers once the first delete has begun.
    struct Taken(
        std::sync::Arc<std::sync::Mutex<simulator::Account>>,
        &'static str,
    );

    impl spelter::Reporter for Taken {
        fn event(&self, event: spelter::Event<'_>) {
            if let spelter::Event::Started { .. } = event {
                let mut account = self.0.lock().unwrap();
                let mut scripts = account.scripts.iter_mut();
                let (_, script) = scripts.find(|(name, _)| name.contains(self.1)).unwrap();
                script.metadata["tags"] = serde_json::json!(["spelter-owner-somebody"]);
            }
        }
    }

    #[tokio::test]
    async fn a_circle_stays_while_one_of_it_has_another_owner() {
        for taken in ["-api-", "-billing-"] {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let options = Options::stage("prod");
            for program in [apart, together] {
                let app = app(&server, &state, program);
                prebuilt(app.deploy(&options)).await.unwrap();
            }
            let app = app(&server, &state, together);
            let takes = Taken(account.clone(), taken);
            let destroy = app.destroy_with(&options, &takes, &spelter::ApproveAll);
            let refused = prebuilt(destroy).await.unwrap_err().to_string();
            assert!(
                refused.contains(" has another owner by now, so "),
                "{refused}"
            );
            assert_eq!(account.lock().unwrap().scripts.len(), 2, "{taken}");
        }
    }

    #[tokio::test]
    async fn a_worker_goes_once_the_one_that_kept_it_has_gone() {
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), |cx| {
            cx.add(Worker::new("Api").handler(serve));
        });
        let options = Options::stage("prod");
        prebuilt(app.deploy(&options)).await.unwrap();
        {
            let mut account = account.lock().unwrap();
            let api = account.scripts.keys().next().unwrap().clone();
            let mut other = simulator::Script::default();
            other.metadata["bindings"] =
                serde_json::json!([{"type": "service", "name": "O", "service": api}]);
            account.scripts.insert("somebody-else".into(), other);
            account.leaves = Some("somebody-else".into());
        }
        prebuilt(app.destroy(&options)).await.unwrap();
        assert!(account.lock().unwrap().scripts.is_empty());
    }

    #[tokio::test]
    async fn a_worker_that_somebody_uses_keeps_its_workflows() {
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), |cx| {
            let api = Worker::new("Api").handler(serve);
            cx.add(api.runs::<every_binding::Refund>().destroy());
        });
        let options = Options::stage("prod");
        prebuilt(app.deploy(&options)).await.unwrap();
        let workflows = account.lock().unwrap().workflows.clone();
        assert_eq!(workflows.len(), 1);
        {
            let mut account = account.lock().unwrap();
            let api = account.scripts.keys().next().unwrap().clone();
            let mut other = simulator::Script::default();
            other.metadata["bindings"] =
                serde_json::json!([{"type": "service", "name": "O", "service": api}]);
            account.scripts.insert("somebody-else".into(), other);
        }
        let refused = prebuilt(app.destroy(&options)).await.unwrap_err();
        let refused = refused.to_string();
        assert!(
            refused.contains("somebody-else still uses Api ("),
            "{refused}"
        );
        assert_eq!(account.lock().unwrap().workflows, workflows);
        account.lock().unwrap().scripts.remove("somebody-else");
        prebuilt(app.destroy(&options)).await.unwrap();
        let account = account.lock().unwrap();
        assert!(account.scripts.is_empty() && account.workflows.is_empty());
    }

    #[tokio::test]
    async fn a_worker_of_a_circle_stays_while_another_of_the_stack_is_kept() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        fn kept(cx: &Scope) {
            let billing = cx.add(Billing.declare(cx.info()).retain());
            cx.bind::<Billing>(&billing).add(Api);
        }
        for program in [apart, kept] {
            let app = app(&server, &state, program);
            prebuilt(app.deploy(&options)).await.unwrap();
        }
        let refused = prebuilt(app(&server, &state, kept).destroy(&options)).await;
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.contains(" still uses Api (web-api-prod-"),
            "{refused}"
        );
        assert!(
            refused.contains("), so it stays. Remove its binding"),
            "{refused}"
        );
        assert_eq!(account.lock().unwrap().scripts.len(), 2);
    }
}

mod tails {
    use super::*;
    use crate::tail;

    spelter::declare! {
        pub Watch: Worker<()> = Worker::new("Watch").handler(watch);
        pub Deaf: Worker<()> = Worker::new("Deaf").handler(serve);
        pub Echo: Worker<()> = Worker::new("Echo").handler(watch).tailed_by::<Echo>();
        pub Ping: Worker<()> = Worker::new("Ping").handler(watch).tailed_by::<Pong>();
        pub Pong: Worker<()> = Worker::new("Pong").handler(watch).tailed_by::<Ping>();
    }

    async fn watch(_: &(), _: tail::Events) -> spelter::Result<()> {
        Ok(())
    }

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        api: impl Fn() -> Worker<()> + Send + Sync + 'static,
    ) -> spelter::App {
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                cx.add(api());
                async { Ok(()) }
            })
    }

    fn api() -> Worker<()> {
        let api = Worker::new("Api").handler(serve);
        api.tailed_by::<Watch>().tailed_by::<Watch>().into()
    }

    #[tokio::test]
    async fn a_consumer_is_made_first_let_go_first_and_one_added_by_hand_is_drift() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let plan = prebuilt(app(&server, &state, api).plan(&options)).await;
        let plan = plan.unwrap().to_string();
        assert!(
            plan.contains("\n    + may send its events to Watch\n"),
            "{plan}"
        );
        prebuilt(app(&server, &state, api).deploy(&options))
            .await
            .unwrap();
        let named = |prefix: &str| {
            let account = account.lock().unwrap();
            let mut names = account.scripts.keys();
            names.find(|name| name.starts_with(prefix)).unwrap().clone()
        };
        let (api_script, watch) = (named("web-api-"), named("web-watch-"));
        let uploaded = || {
            let account = account.lock().unwrap();
            account.scripts[&api_script].metadata["tail_consumers"].clone()
        };
        assert_eq!(uploaded(), serde_json::json!([{"service": watch}]));
        let again = prebuilt(app(&server, &state, api).plan(&options)).await;
        assert!(again.unwrap().is_noop());

        let by_hand = serde_json::json!([{"service": watch}, {"service": "by-hand"}]);
        (account
            .lock()
            .unwrap()
            .scripts
            .get_mut(&api_script)
            .unwrap())
        .metadata["tail_consumers"] = by_hand;
        let drift = prebuilt(app(&server, &state, api).drift(&options)).await;
        assert_eq!(drift.unwrap().resources["Api"], spelter::Drift::Changed);
        let mut repair = Options::stage("prod");
        repair.force = true;
        prebuilt(app(&server, &state, api).deploy(&repair))
            .await
            .unwrap();
        assert_eq!(uploaded(), serde_json::json!([{"service": watch}]));

        let alone = || Worker::new("Api").handler(serve).into();
        let before = account.lock().unwrap().writes.len();
        prebuilt(app(&server, &state, alone).deploy(&options))
            .await
            .unwrap();
        let writes = account.lock().unwrap().writes[before..].to_vec();
        let at = |write: String| writes.iter().position(|w| *w == write);
        let let_go = at(format!("PUT workers/scripts/{api_script}"));
        let deleted = at(format!("DELETE workers/workers/{watch}"));
        assert!(let_go.is_some() && let_go < deleted, "{writes:?}");
        assert!(uploaded().is_null());
    }

    #[tokio::test]
    async fn a_worker_nobody_tails_is_recorded_as_it_was_before_there_were_consumers() {
        let (server, _account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let alone = || Worker::new("Api").handler(serve).into();
        prebuilt(app(&server, &state, alone).deploy(&options))
            .await
            .unwrap();
        let rows = app(&server, &state, alone).resources(&options).await;
        let mut row = serde_json::to_value(&rows.unwrap()[0]).unwrap();
        let attrs = row["current"]["attrs"].as_object_mut().unwrap();
        assert_eq!(attrs.remove("tailed_by"), None);
        let row: spelter::Row = serde_json::from_value(row).unwrap();
        let lock = spelter::StateStore::lock(&state, "web", "prod")
            .await
            .unwrap();
        lock.put(&row).await.unwrap();
        drop(lock);
        let drift = app(&server, &state, alone).drift(&options).await.unwrap();
        assert_eq!(drift.exit_code(), 0);
        let plan = prebuilt(app(&server, &state, alone).plan(&options)).await;
        assert!(plan.unwrap().is_noop());
        prebuilt(app(&server, &state, api).deploy(&options))
            .await
            .unwrap();
        let rows = app(&server, &state, api).resources(&options).await.unwrap();
        let rows = serde_json::to_value(&rows).unwrap();
        let mut attrs = (rows.as_array().unwrap().iter()).map(|row| &row["current"]["attrs"]);
        assert!(attrs.any(|attrs| attrs["tailed_by"].is_array()), "{rows}");
    }

    #[tokio::test]
    async fn consumers_may_share_the_name_of_their_type() {
        mod audit {
            spelter::declare! {
                pub Watch: super::Worker<()> = super::Worker::new("Audit").handler(super::watch);
                pub Watch2: super::Worker<()> = super::Worker::new("Second").handler(super::watch);
            }
        }
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), || {
            let api = Worker::new("Api").handler(serve);
            let api = api.tailed_by::<Watch>().tailed_by::<audit::Watch>();
            api.tailed_by::<audit::Watch2>().into()
        });
        prebuilt(app.deploy(&Options::stage("prod"))).await.unwrap();
        let account = account.lock().unwrap();
        let api = (account.scripts.iter()).find(|(name, _)| name.starts_with("web-api-"));
        let consumers = api.unwrap().1.metadata["tail_consumers"]
            .as_array()
            .unwrap();
        let named = |prefix: &str| {
            let mut names = consumers.iter().map(|c| c["service"].as_str().unwrap());
            names.any(|name| name.starts_with(prefix))
        };
        assert_eq!(consumers.len(), 3);
        for prefix in ["web-watch-", "web-audit-", "web-second-"] {
            assert!(named(prefix), "{consumers:?}");
        }
    }

    #[tokio::test]
    async fn a_consumer_that_takes_no_events_and_a_circle_are_refused() {
        let (server, account) = simulator::account().await;
        type Declared = fn() -> Worker<()>;
        let refusals: [(Declared, &str); 3] = [
            (
                || Worker::new("Api").handler(serve).tailed_by::<Deaf>().into(),
                "the Worker Api is tailed by the Worker Deaf, which has no handler for its events; give it one that takes tail::Events, or name a Worker that has one",
            ),
            (
                || Worker::new("Api").handler(serve).tailed_by::<Echo>().into(),
                "the Worker Echo is tailed by Echo, so each batch of events would cause another without end; remove one .tailed_by()",
            ),
            (
                || Worker::new("Api").handler(serve).tailed_by::<Ping>().into(),
                "the Worker Ping is tailed by Pong, which is tailed by Ping, so each batch of events would cause another without end; remove one .tailed_by()",
            ),
        ];
        for (worker, says) in refusals {
            let app = app(&server, &MemoryState::new(), worker);
            let refused = prebuilt(app.plan(&Options::stage("prod"))).await;
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains(says), "{refused}");
        }
        assert!(account.lock().unwrap().writes.is_empty());
    }
}

#[tokio::test]
async fn a_worker_with_a_browser_needs_a_date_with_quick_actions() {
    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ReaderDeps {
        browser: crate::browser::Run,
    }
    async fn reader(_: &ReaderDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }
    let (server, _account) = simulator::account().await;
    let app = Stack::new("web")
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(MemoryState::new())
        .program(|cx| {
            let reader = Worker::new("Reader").handler(reader);
            cx.add(reader.compatibility_date("2026-03-23"));
            async { Ok(()) }
        });
    let refused = prebuilt(app.plan(&Options::stage("prod"))).await;
    let refused = refused.unwrap_err().to_string();
    assert!(
        refused.contains("the binding BROWSER runs quick actions, which need a compatibility date of 2026-03-24 or later, and the Worker has 2026-03-23: write .compatibility_date(\"2026-03-24\") or a later date"),
        "{refused}"
    );
}

mod mtls_client {
    use super::*;
    use crate::mtls::{Certificate, Client};

    static PEM: std::sync::Mutex<&'static str> = std::sync::Mutex::new("PEM-1");

    spelter::declare! {
        pub Origin: Certificate = Certificate::new("Origin", *PEM.lock().unwrap());
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct CallerDeps {
        origin: Client<Origin>,
    }

    async fn caller(_: &CallerDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    spelter::declare! {
        pub Authority: Certificate = Certificate::new("Authority", "PEM").ca(true);
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct AuthorityDeps {
        authority: Client<Authority>,
    }

    async fn authority(_: &AuthorityDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn a_worker_presents_no_certificate_authority() {
        let (server, account) = simulator::account().await;
        let app = Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(MemoryState::new())
            .program(|cx| {
                cx.add(Worker::new("Front").handler(authority));
                async { Ok(()) }
            });
        let dir = module();
        let contract = &<AuthorityDeps as spelter::Bindings<Worker>>::CONTRACT;
        fs::write(
            dir.path().join("index_bg.wasm"),
            crate::build::evidence(contract),
        )
        .unwrap();
        let prebuilt = Artifact::from_path(dir.path()).unwrap();
        let options = Options::stage("prod");
        let planned = app.plan(&options);
        let refused = crate::build::PREBUILT.scope(prebuilt, planned).await;
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.contains("the binding AUTHORITY presents the mTLS certificate Authority, which is declared a certificate authority with .ca(true), and a Worker presents only a client certificate: bind one declared without .ca(true)"),
            "{refused}"
        );
        assert!(account.lock().unwrap().writes.is_empty());
    }

    static BUSY_PEM: std::sync::Mutex<&'static str> = std::sync::Mutex::new("PEM-1");

    spelter::declare! {
        pub Busy: Certificate = Certificate::new("Busy", *BUSY_PEM.lock().unwrap());
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct BusyDeps {
        busy: Client<Busy>,
    }

    async fn busy(_: &BusyDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn a_certificate_cloudflare_still_says_is_in_use_is_deleted_again_and_then_named() {
        let (server, account) = simulator::account().await;
        let dir = module();
        let contract = &<BusyDeps as spelter::Bindings<Worker>>::CONTRACT;
        fs::write(
            dir.path().join("index_bg.wasm"),
            crate::build::evidence(contract),
        )
        .unwrap();
        let prebuilt = Artifact::from_path(dir.path()).unwrap();
        let state = MemoryState::new();
        let deploy = async |pem: &'static str| {
            *BUSY_PEM.lock().unwrap() = pem;
            let app = Stack::new("web")
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(state.clone())
                .program(|cx| {
                    cx.add(Worker::new("Presenting").handler(busy));
                    async { Ok(()) }
                });
            let options = Options::stage("prod");
            crate::build::PREBUILT
                .scope(prebuilt.clone(), app.deploy(&options))
                .await
        };
        deploy("PEM-1").await.unwrap();
        account.lock().unwrap().mtls_busy = 3;
        deploy("PEM-2").await.unwrap();
        assert_eq!(account.lock().unwrap().plain["mtls_certificates"].len(), 1);
        account.lock().unwrap().mtls_busy = u32::MAX;
        let refused = deploy("PEM-3").await.unwrap_err().to_string();
        assert!(
            refused.contains("Cloudflare.MtlsCertificate ")
                && refused.contains(" is still in use after half a minute of deletes (code 1476): a Worker, in this stack or another, still presents it. Remove that binding, then deploy again"),
            "{refused}"
        );
    }

    static NAMED_PEM: std::sync::Mutex<&'static str> = std::sync::Mutex::new("PEM-1");
    static NAME: std::sync::Mutex<&'static str> = std::sync::Mutex::new("origin");

    spelter::declare! {
        pub Named: Certificate = Certificate::new("Named", *NAMED_PEM.lock().unwrap())
            .name(*NAME.lock().unwrap());
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct PresenterDeps {
        origin: Client<Named>,
    }

    async fn presenter(_: &PresenterDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn a_certificate_named_by_hand_that_a_worker_presents_is_replaced_only_under_a_new_name()
    {
        use spelter::Bindings;
        let (server, account) = simulator::account().await;
        let dir = module();
        let evidence = crate::build::evidence(&<PresenterDeps as Bindings<Worker>>::CONTRACT);
        fs::write(dir.path().join("index_bg.wasm"), evidence).unwrap();
        let prebuilt = Artifact::from_path(dir.path()).unwrap();
        let state = MemoryState::new();
        let app = || {
            Stack::new("web")
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(state.clone())
                .program(|cx| {
                    cx.add(Worker::new("Presenter").handler(presenter));
                    async { Ok(()) }
                })
        };
        let options = Options::stage("prod");
        let deploy = async || {
            let app = app();
            crate::build::PREBUILT
                .scope(prebuilt.clone(), app.deploy(&options))
                .await
        };
        let certificates = || {
            let account = account.lock().unwrap();
            let all = account.plain["mtls_certificates"].iter();
            let named = |c: &serde_json::Value| (c["id"].to_string(), c["name"].to_string());
            all.map(named).collect::<Vec<_>>()
        };
        deploy().await.unwrap();
        let first = certificates();
        *NAMED_PEM.lock().unwrap() = "PEM-2";
        let writes = account.lock().unwrap().writes.len();
        let refused = deploy().await.unwrap_err().to_string();
        assert!(
            refused.contains("the binding NAMED presents the mTLS certificate origin, which the changed certificate replaces under the same name, and Cloudflare keeps names unique and deletes no certificate a Worker uses, so the old one cannot go first: give the certificate another name in the same deploy, and the new one is made first and the binding moves to it"),
            "{refused}"
        );
        assert_eq!(account.lock().unwrap().writes.len(), writes);
        assert_eq!(certificates(), first);
        *NAME.lock().unwrap() = "origin-2";
        let before = account.lock().unwrap().writes.len();
        deploy().await.unwrap();
        let now = certificates();
        assert!(
            now.len() == 1 && now[0].1 == "\"origin-2\"" && now[0].0 != first[0].0,
            "{now:?}"
        );
        let writes = account.lock().unwrap().writes[before..].to_vec();
        let at = |prefix: &str| writes.iter().position(|w| w.starts_with(prefix)).unwrap();
        assert!(
            at("POST mtls_certificates") < at("PUT workers/scripts/")
                && at("PUT workers/scripts/") < at("DELETE mtls_certificates"),
            "{writes:?}"
        );
    }

    #[tokio::test]
    async fn a_changed_certificate_moves_the_binding_in_the_same_deploy() {
        use spelter::Bindings;
        let (server, account) = simulator::account().await;
        let dir = module();
        let evidence = crate::build::evidence(&<CallerDeps as Bindings<Worker>>::CONTRACT);
        fs::write(dir.path().join("index_bg.wasm"), evidence).unwrap();
        let prebuilt = Artifact::from_path(dir.path()).unwrap();
        let state = MemoryState::new();
        let app = || {
            Stack::new("web")
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(state.clone())
                .program(|cx| {
                    cx.add(Worker::new("Caller").handler(caller));
                    async { Ok(()) }
                })
        };
        let options = Options::stage("prod");
        let bound = || {
            let account = account.lock().unwrap();
            let script = account.scripts.values().next().unwrap();
            let mut bindings = script.metadata["bindings"].as_array().unwrap().iter();
            bindings.find(|b| b["name"] == "ORIGIN").unwrap().clone()
        };
        let certificates = || {
            let account = account.lock().unwrap();
            let all = account.plain["mtls_certificates"].iter();
            all.map(|c| c["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let plan = crate::build::PREBUILT
            .scope(prebuilt.clone(), app().plan(&options))
            .await;
        let plan = plan.unwrap().to_string();
        assert!(plan.contains("\n    + may present Origin\n"), "{plan}");
        crate::build::PREBUILT
            .scope(prebuilt.clone(), app().deploy(&options))
            .await
            .unwrap();
        let first = certificates();
        assert_eq!(
            bound(),
            serde_json::json!({"name": "ORIGIN", "type": "mtls_certificate", "certificate_id": first[0]})
        );
        *PEM.lock().unwrap() = "PEM-2";
        let plan = crate::build::PREBUILT
            .scope(prebuilt.clone(), app().plan(&options))
            .await;
        let plan = plan.unwrap();
        assert_eq!(plan.change("Origin").unwrap().action, Action::Replace);
        let before = account.lock().unwrap().writes.len();
        crate::build::PREBUILT
            .scope(prebuilt.clone(), app().deploy(&options))
            .await
            .unwrap();
        let now = certificates();
        assert!(now.len() == 1 && now[0] != first[0], "{now:?}");
        assert_eq!(bound()["certificate_id"], serde_json::json!(now[0]));
        let writes = account.lock().unwrap().writes[before..].to_vec();
        let at = |prefix: &str| writes.iter().position(|w| w.starts_with(prefix)).unwrap();
        assert!(
            at("POST mtls_certificates") < at("PUT workers/scripts/")
                && at("PUT workers/scripts/") < at("DELETE mtls_certificates"),
            "{writes:?}"
        );
    }
}

mod private {
    use super::*;
    use crate::private::{Client, Service};
    use crate::tunnel::Tunnel;

    spelter::declare! {
        pub Office: Tunnel = Tunnel::new("Office");
        pub Wiki: Service = |cx: &Scope| {
            Service::http("Wiki", "wiki.internal", &cx.resolve::<Office>().id)
        };
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        wiki: Client<Wiki>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn alone(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn a_worker_is_given_one_service_and_lets_go_before_it_and_its_tunnel_go() {
        use spelter::Bindings;
        let (server, account) = simulator::account().await;
        let dir = module();
        let evidence = crate::build::evidence(&<ApiDeps as Bindings<Worker>>::CONTRACT);
        fs::write(dir.path().join("index_bg.wasm"), evidence).unwrap();
        let prebuilt = Artifact::from_path(dir.path()).unwrap();
        let state = MemoryState::new();
        let app = |program: fn(&mut Scope)| {
            Stack::new("web")
                .state_key(spelter::Secret::new([7; 32]))
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(state.clone())
                .program(move |mut cx| async move {
                    program(&mut cx);
                    Ok(())
                })
        };
        let options = Options::stage("prod");
        let built = &crate::build::PREBUILT;
        let deploy = async |program| {
            let before = account.lock().unwrap().writes.len();
            let app = app(program);
            let plan = built.scope(prebuilt.clone(), app.plan(&options)).await;
            built
                .scope(prebuilt.clone(), app.deploy(&options))
                .await
                .unwrap();
            let writes = account.lock().unwrap().writes[before..].to_vec();
            (plan.unwrap().to_string(), writes)
        };
        let order = |writes: &[String], expected: &[&str]| {
            let at = |prefix: &&str| writes.iter().position(|w| w.starts_with(prefix));
            let at: Vec<_> = expected.iter().map(at).collect();
            assert!(
                at.is_sorted() && at.iter().all(Option::is_some),
                "{writes:?}"
            );
        };
        let reading: fn(&mut Scope) = |cx| {
            cx.add(Worker::new("Api").handler(api));
        };

        let (plan, writes) = deploy(reading).await;
        assert!(
            plan.contains("\n    + may send requests to Wiki\n"),
            "{plan}"
        );
        order(
            &writes,
            &[
                "POST cfd_tunnel",
                "POST connectivity/",
                "PUT workers/scripts/",
            ],
        );
        {
            let account = account.lock().unwrap();
            let script = account.scripts.values().next().unwrap();
            let bindings = script.metadata["bindings"].as_array().unwrap();
            let named = |name| bindings.iter().find(|b| b["name"] == name).unwrap().clone();
            let wiki = &account.plain["connectivity/directory/services"][0]["service_id"];
            assert_eq!(
                (named("WIKI"), named("WIKI_URL")),
                (
                    serde_json::json!({"name": "WIKI", "type": "vpc_service", "service_id": wiki}),
                    serde_json::json!({"name": "WIKI_URL", "type": "plain_text", "text": "http://wiki.internal"})
                )
            );
        }

        let (plan, writes) = deploy(|cx| {
            cx.add(Worker::new("Api").handler(alone));
        })
        .await;
        assert!(
            plan.contains("Cloudflare does not say which Workers use a private service"),
            "{plan}"
        );
        order(
            &writes,
            &[
                "PUT workers/scripts/",
                "DELETE connectivity/",
                "DELETE cfd_tunnel/",
            ],
        );
        deploy(reading).await;
        let (_, writes) = deploy(|_| {}).await;
        order(
            &writes,
            &[
                "DELETE workers/",
                "DELETE connectivity/",
                "DELETE cfd_tunnel/",
            ],
        );
    }
}

mod flags {
    use super::*;
    use crate::flags::{App, Flag, Read};

    spelter::declare! {
        pub Flags: App = App::new("Flags");
        pub NewCheckout: Flag<bool, Flags> = |cx: &Scope| Flag::new(cx, "NewCheckout", false);
        pub Limit: Flag<u32, Flags> = |cx: &Scope| Flag::new(cx, "Limit", 10);
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        checkout: Read<NewCheckout>,
        limit: Read<Limit>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn a_scope_that_picks_another_flag_or_another_app_is_refused() {
        let (server, _account) = simulator::account().await;
        let refused = async |program: fn(&Scope)| {
            let app = Stack::new("web")
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(MemoryState::new())
                .program(move |cx| async move {
                    program(&cx);
                    Ok(())
                });
            let refused = app.plan(&Options::stage("prod")).await.map(|_| ());
            refused.unwrap_err().to_string()
        };
        let other_flag = refused(|cx| {
            let old = cx.add(Flag::<bool, Flags>::new(cx, "OldCheckout", false));
            let front = cx.scope("front").bind::<NewCheckout>(&old);
            front.add(Worker::new("Api").handler(api));
        });
        let other_flag = other_flag.await;
        assert!(
            other_flag.contains("a Worker reads the flag NewCheckout by the key and default of its own type, and this scope binds it to OldCheckout"),
            "{other_flag}"
        );
        let other_app = refused(|cx| {
            cx.add(NewCheckout);
            cx.add(Limit);
            let front = cx.scope("front");
            front.add(Flags);
            front.add(Worker::new("Api").handler(api));
        });
        let other_app = other_app.await;
        assert!(
            other_app.contains("a Worker reads the flag NewCheckout through the app front/Flags, which is not the app of that flag"),
            "{other_app}"
        );
    }

    #[tokio::test]
    async fn two_flags_of_an_app_share_its_binding_and_the_worker_lets_go_first() {
        use spelter::Bindings;
        let (server, account) = simulator::account().await;
        let dir = module();
        let evidence = crate::build::evidence(&<ApiDeps as Bindings<Worker>>::CONTRACT);
        fs::write(dir.path().join("index_bg.wasm"), evidence).unwrap();
        let prebuilt = Artifact::from_path(dir.path()).unwrap();
        let state = MemoryState::new();
        let app = |program: fn(&mut Scope)| {
            Stack::new("web")
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(state.clone())
                .program(move |mut cx| async move {
                    program(&mut cx);
                    Ok(())
                })
        };
        let options = Options::stage("prod");
        let built = &crate::build::PREBUILT;
        let reading: fn(&mut Scope) = |cx| {
            cx.add(Worker::new("Api").handler(api));
        };
        let plan = built
            .scope(prebuilt.clone(), app(reading).plan(&options))
            .await;
        let plan = plan.unwrap().to_string();
        assert!(
            plan.contains("\n    + may read a flag and the rest of its app: NewCheckout, Flags\n"),
            "{plan}"
        );
        let deploy = async |program| {
            built
                .scope(prebuilt.clone(), app(program).deploy(&options))
                .await
        };
        deploy(reading).await.unwrap();
        let made = {
            let account = account.lock().unwrap();
            let script = account.scripts.values().next().unwrap();
            let bindings = script.metadata["bindings"].as_array().unwrap();
            let bound: Vec<_> = (bindings.iter().filter(|b| b["type"] == "flagship")).collect();
            let id = &account.plain["flagship/apps"][0]["id"];
            assert_eq!(
                bound,
                [&serde_json::json!({"name": "FLAGS", "type": "flagship", "app_id": id})]
            );
            account.writes.len()
        };
        let other = {
            let mut account = account.lock().unwrap();
            let script = account.scripts.values().next().unwrap().clone();
            account.scripts.insert("their-worker".to_owned(), script);
            made
        };
        let refused = deploy(|_| {}).await.map(|_| ()).unwrap_err().to_string();
        assert!(
            refused.contains(
                "a Worker still reads its flags: their-worker. Take that binding away first"
            ),
            "{refused}"
        );
        account.lock().unwrap().scripts.remove("their-worker");
        deploy(|_| {}).await.unwrap();
        let account = account.lock().unwrap();
        let gone = &account.writes[other..];
        let at = |prefix: &str| gone.iter().position(|write| write.starts_with(prefix));
        assert!(at("DELETE workers/") < at("DELETE flagship/"), "{gone:?}");
        assert!(account.plain["flagship/apps"].is_empty());
    }
}

mod consumers {
    use super::*;
    use crate::{kv, queues};

    spelter::declare! {
        pub Jobs: queues::Queue<String> = queues::Queue::new("Jobs");
        pub Mail: queues::Queue<String> = queues::Queue::new("Mail");
        pub Failed: queues::Queue<String> = queues::Queue::new("Failed");
        pub Notes: kv::Namespace = kv::Namespace::new("Notes").title("hand-named-notes");
    }

    async fn jobs(_: &(), _: queues::Batch<Jobs>) -> spelter::Result<()> {
        Ok(())
    }

    async fn mail(_: &(), _: queues::Batch<Mail>) -> spelter::Result<()> {
        Ok(())
    }

    fn replace_consumer(account: &std::sync::Mutex<simulator::Account>) -> usize {
        let mut account = account.lock().unwrap();
        account.consumers.values_mut().next().unwrap().id = "replacement".into();
        account.writes.len()
    }

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        program: impl Fn(Scope) + Send + Sync + 'static,
    ) -> spelter::App {
        let program = std::sync::Arc::new(program);
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                program(cx);
                async { Ok(()) }
            })
    }

    #[tokio::test]
    async fn a_worker_is_uploaded_with_its_four_marks() {
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), |cx| {
            cx.scope("team").add(Worker::new("Api").handler(jobs));
        });
        prebuilt(app.deploy(&Options::stage("prod"))).await.unwrap();
        let account = account.lock().unwrap();
        let script = account.scripts.values().next().unwrap();
        let mut tags: Vec<String> =
            serde_json::from_value(script.metadata["tags"].clone()).unwrap();
        tags.sort();
        assert_eq!(tags[0], "spelter-id-team/Api");
        assert!(tags[1].starts_with("spelter-owner-"), "{tags:?}");
        assert_eq!(tags[2..], ["spelter-stack-web", "spelter-stage-prod"]);
    }

    #[tokio::test]
    async fn saved_destroy_allows_a_delivery_that_already_ended() {
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), |cx| {
            cx.add(Worker::new("Api").handler(jobs));
        });
        let options = Options::stage("prod");
        prebuilt(app.deploy(&options)).await.unwrap();
        let (plan, saved) = prebuilt(app.review_destroy(&options)).await.unwrap();
        assert!(plan.render(false).contains("delivery from queue"));
        let cloud = Cloudflare::mock(server.uri()).account(ACCOUNT);
        let script = account
            .lock()
            .unwrap()
            .scripts
            .keys()
            .next()
            .unwrap()
            .clone();
        let waits = cloud.worker_contents(Some(&script)).await.unwrap().waits;
        let addresses = [waits[0].address.clone()];
        let exists =
            || <Cloudflare as spelter::Provider<Worker<()>>>::exists(&cloud, None, &addresses);
        assert_eq!(exists().await.unwrap(), [true]);
        account.lock().unwrap().consumers.clear();
        assert_eq!(exists().await.unwrap(), [false]);
        prebuilt(app.apply_saved(&saved, saved.digest(), false))
            .await
            .unwrap();
        assert!(account.lock().unwrap().scripts.is_empty());
    }

    #[tokio::test]
    async fn two_namespaces_of_a_program_never_own_one_even_with_adopt() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = |notes: &'static str, shadow: Option<&'static str>| {
            app(&server, &state, move |cx| {
                cx.add(kv::Namespace::new("Notes").title(notes));
                if let Some(title) = shadow {
                    cx.add(kv::Namespace::new("Shadow").title(title).adopt());
                }
            })
        };
        let refused = async |app: spelter::App| app.deploy(&options).await.unwrap_err().to_string();
        let both =
            "Notes and Shadow claim the same physical object of type Cloudflare.KV.Namespace";
        let error = refused(program("shared", Some("shared"))).await;
        assert!(error.contains(both), "{error}");
        assert!(account.lock().unwrap().kv.is_empty());
        program("shared", None).deploy(&options).await.unwrap();
        for notes in ["shared", "moved"] {
            let error = refused(program(notes, Some("shared"))).await;
            assert!(error.contains(both), "{error}");
        }
        assert_eq!(account.lock().unwrap().kv.len(), 1);
        program("moved", None).deploy(&options).await.unwrap();
        program("moved", Some("shared"))
            .deploy(&options)
            .await
            .unwrap();
        assert_eq!(account.lock().unwrap().kv.len(), 2);
    }

    #[tokio::test]
    async fn adoption_refuses_a_namespace_replaced_after_review() {
        use spelter::futures::future::BoxFuture;
        struct Swap(std::sync::Arc<std::sync::Mutex<simulator::Account>>);
        impl spelter::Approver for Swap {
            fn plan<'a>(&'a self, plan: &'a spelter::Plan) -> BoxFuture<'a, bool> {
                assert_eq!(plan.change("Data").unwrap().action, Action::Adopt);
                let mut account = self.0.lock().unwrap();
                let original = account.kv.remove("original").unwrap();
                account.kv.insert("replacement".into(), original);
                Box::pin(async { true })
            }
            fn amendment<'a>(&'a self, _: spelter::Amendment<'a>) -> BoxFuture<'a, bool> {
                panic!()
            }
        }
        let (server, account) = simulator::account().await;
        account.lock().unwrap().kv.insert(
            "original".into(),
            simulator::Kv {
                title: "shared".into(),
                jurisdiction: None,
            },
        );
        let app = app(&server, &MemoryState::new(), |cx| {
            cx.add(kv::Namespace::new("Data").title("shared"));
        });
        let mut options = Options::stage("prod");
        options.adopt = true;
        let error = app
            .deploy_with(&options, &spelter::Silent, &Swap(account.clone()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Plan again"), "{error}");
        assert!(account.lock().unwrap().writes.is_empty());
    }

    #[tokio::test]
    async fn adoption_refuses_an_existing_worker_at_plan_time() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"success":true,"result":{"tags":[],"deployments":[]}}),
            ))
            .mount(&server)
            .await;
        let app = app(&server, &MemoryState::new(), |cx| {
            cx.add(Worker::new("Api").handler(serve).adopt());
        });
        let error = prebuilt(app.plan(&Options::stage("prod")))
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("another name"), "{error}");
    }

    #[derive(Default)]
    struct Told(std::sync::Mutex<Vec<String>>);

    impl spelter::Reporter for Told {
        fn event(&self, event: spelter::Event<'_>) {
            if let spelter::Event::Finished {
                tells: Some(tells), ..
            } = event
            {
                self.0.lock().unwrap().push(tells.to_owned());
            }
        }
    }

    #[tokio::test]
    async fn only_the_deploy_that_makes_an_address_says_that_it_is_new() {
        let (server, account) = simulator::account().await;
        account.lock().unwrap().subdomain = Some("team".into());
        let state = MemoryState::new();
        let deploy = async |public: bool, cpu: u32| {
            let app = app(&server, &state, move |cx| {
                let api = Worker::new("Api").handler(serve).cpu_ms(cpu);
                match public {
                    true => cx.add(api.public()),
                    false => cx.add(api),
                };
            });
            let (told, options) = (Told::default(), Options::stage("prod"));
            let deploy = app.deploy_with(&options, &told, &spelter::ApproveAll);
            prebuilt(deploy).await.unwrap();
            told.0.into_inner().unwrap()
        };
        assert_eq!(deploy(false, 10).await, [""; 0]);
        let told = deploy(true, 10).await;
        let [new] = &told[..] else { panic!("{told:?}") };
        assert!(new.starts_with("https://web-api-prod-"), "{new}");
        assert!(
            new.ends_with(".team.workers.dev is a new address. For up to half a minute Cloudflare can answer 404 with error code 1042."),
            "{new}"
        );
        assert_eq!(deploy(true, 10).await, [""; 0]);
        assert_eq!(deploy(true, 20).await, [""; 0]);
        assert_eq!(deploy(false, 20).await, [""; 0]);
        assert_eq!(deploy(true, 20).await, told);
    }

    #[tokio::test]
    async fn drift_reports_a_private_worker_exposed_on_workers_dev() {
        let (server, account) = simulator::account().await;
        let app = app(&server, &MemoryState::new(), |cx| {
            cx.add(Worker::new("Api").handler(serve));
        });
        let options = Options::stage("prod");
        prebuilt(app.deploy(&options)).await.unwrap();
        account
            .lock()
            .unwrap()
            .scripts
            .values_mut()
            .next()
            .unwrap()
            .workers_dev = true;
        let drift = prebuilt(app.drift(&options)).await.unwrap();
        assert_eq!(drift.resources["Api"], spelter::Drift::Changed);
    }

    #[tokio::test]
    async fn one_worker_consumes_two_queues_each_with_its_own_settings() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let worker = || {
            Worker::new("Inbox")
                .handler(jobs)
                .batch_size(50)
                .batch_window(2)
                .max_retries(5)
                .dead_letter_queue::<Failed>()
                .handler(mail)
                .max_concurrency(3)
        };
        let options = Options::stage("prod");
        let plan = prebuilt(
            app(&server, &state, move |cx| {
                cx.add(worker());
            })
            .plan(&options),
        )
        .await
        .unwrap();
        for id in [
            "InboxJobsConsumer",
            "InboxMailConsumer",
            "Jobs",
            "Mail",
            "Failed",
        ] {
            assert_eq!(plan.change(id).unwrap().action, Action::Create, "{id}");
        }
        prebuilt(
            app(&server, &state, move |cx| {
                cx.add(worker());
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        {
            let account = account.lock().unwrap();
            let queue = |name: &str| {
                account
                    .queues
                    .iter()
                    .find(|(_, q)| q.name.contains(&format!("-{name}-")))
                    .map(|(id, q)| (id.clone(), q.name.clone()))
                    .unwrap()
            };
            let (jobs_id, jobs_name) = queue("jobs");
            let (mail_id, mail_name) = queue("mail");
            let (_, failed_name) = queue("failed");
            let (script, upload) = account.scripts.iter().next().unwrap();
            let jobs = &account.consumers[&jobs_id];
            assert_eq!(&jobs.script, script);
            assert_eq!(
                jobs.settings,
                serde_json::json!({"batch_size": 50, "max_wait_time_ms": 2000, "max_retries": 5})
            );
            assert_eq!(
                jobs.dead_letter_queue.as_deref(),
                Some(failed_name.as_str())
            );
            let mail = &account.consumers[&mail_id];
            assert_eq!(mail.settings, serde_json::json!({"max_concurrency": 3}));
            let queues = upload.metadata["bindings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["name"] == "SPELTER_QUEUES")
                .unwrap()["text"]
                .as_str()
                .unwrap()
                .to_owned();
            let queues: serde_json::Value = serde_json::from_str(&queues).unwrap();
            assert_eq!(
                queues,
                serde_json::json!({jobs_name: "JOBS", mail_name: "MAIL"})
            );
        }
        let writes = account.lock().unwrap().writes.len();
        let again = prebuilt(
            app(&server, &state, move |cx| {
                cx.add(worker());
            })
            .plan(&options),
        )
        .await
        .unwrap();
        assert!(again.is_noop(), "{again}");
        assert_eq!(account.lock().unwrap().writes.len(), writes);
        prebuilt(app(&server, &state, |_| {}).destroy(&options))
            .await
            .unwrap();
        let account = account.lock().unwrap();
        assert!(account.consumers.is_empty() && account.queues.is_empty());
        assert!(account.scripts.is_empty());
    }

    #[tokio::test]
    async fn replacing_a_consumer_at_the_same_script_requires_adoption() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let mut options = Options::stage("prod");
        let deploy = |retries: u32| {
            app(&server, &state, move |cx| {
                cx.add(Worker::new("Api").handler(jobs).max_retries(retries));
            })
        };
        prebuilt(deploy(3).deploy(&options)).await.unwrap();
        let before = replace_consumer(&account);
        let error = prebuilt(deploy(5).plan(&options))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("its recorded object is gone and another is in its place"),
            "{error}"
        );
        assert!(error.contains("adopt"), "{error}");
        assert_eq!(account.lock().unwrap().writes.len(), before);
        options.adopt = true;
        prebuilt(deploy(5).deploy(&options)).await.unwrap();
        let account = account.lock().unwrap();
        let consumer = account.consumers.values().next().unwrap();
        assert_eq!(consumer.id, "replacement");
        assert_eq!(consumer.settings["max_retries"], 5);
    }

    #[tokio::test]
    async fn applying_does_not_take_a_replacement_at_the_same_script() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let deployed = prebuilt(
            app(&server, &state, |cx| {
                cx.add(Worker::new("Api").handler(jobs));
            })
            .deploy(&Options::stage("prod")),
        )
        .await
        .unwrap();
        let attrs: queues::ConsumerAttrs =
            serde_json::from_value(deployed.resources["ApiJobsConsumer"].clone()).unwrap();
        let props: queues::ConsumerProps = serde_json::from_value(serde_json::json!({
            "queue": attrs.queue, "script":attrs.script, "max_retries":5
        }))
        .unwrap();
        let before = replace_consumer(&account);
        let provider = Cloudflare::mock(server.uri()).account(ACCOUNT);
        let given = Default::default();
        let error = provider
            .consumer_apply(spelter::Apply {
                adopting: false,
                unfinished: false,
                protected: false,
                identity: spelter::Identity {
                    stack: "web",
                    stage: "prod",
                    id: "ApiJobsConsumer",
                    instance: "original",
                    naming_id: None,
                },
                props: &props,
                secrets: &(),
                given: &given,
                prior: None,
                attrs: Some(&attrs),
                expected: None,
                changes: &spelter::Changes::default(),
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind(), spelter::ErrorKind::Conflict);
        assert!(error.to_string().contains("--adopt"));
        assert_eq!(account.lock().unwrap().writes.len(), before);
    }

    #[tokio::test]
    async fn a_consumer_update_whose_consumer_is_gone_plans_again() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let deployed = prebuilt(
            app(&server, &state, |cx| {
                cx.add(Worker::new("Api").handler(jobs));
            })
            .deploy(&Options::stage("prod")),
        )
        .await
        .unwrap();
        let attrs: queues::ConsumerAttrs =
            serde_json::from_value(deployed.resources["ApiJobsConsumer"].clone()).unwrap();
        let props = |retries: Option<u32>| -> queues::ConsumerProps {
            serde_json::from_value(serde_json::json!({
                "queue": attrs.queue, "script": attrs.script, "max_retries": retries
            }))
            .unwrap()
        };
        let (previous, next) = (props(None), props(Some(5)));
        account.lock().unwrap().consumers.clear();
        let before = account.lock().unwrap().writes.len();
        let (given, sealed) = (Default::default(), Default::default());
        let error = Cloudflare::mock(server.uri())
            .account(ACCOUNT)
            .consumer_apply(spelter::Apply {
                adopting: false,
                unfinished: false,
                protected: false,
                identity: spelter::Identity {
                    stack: "web",
                    stage: "prod",
                    id: "ApiJobsConsumer",
                    instance: "original",
                    naming_id: None,
                },
                props: &next,
                secrets: &(),
                given: &given,
                prior: Some(spelter::Prior {
                    props: &previous,
                    attrs: &attrs,
                    given: &sealed,
                }),
                attrs: Some(&attrs),
                expected: None,
                changes: &spelter::Changes::default(),
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind(), spelter::ErrorKind::NotFound);
        assert!(error.to_string().ends_with("Plan again"), "{error}");
        let account = account.lock().unwrap();
        assert!(account.consumers.is_empty());
        assert_eq!(account.writes.len(), before);
    }

    #[tokio::test]
    async fn a_consumer_deletion_racing_a_replacement_refuses_and_deletes_nothing() {
        let (server, account) = simulator::account().await;
        let deployed = prebuilt(
            app(&server, &MemoryState::new(), |cx| {
                cx.add(Worker::new("Api").handler(jobs));
            })
            .deploy(&Options::stage("prod")),
        )
        .await
        .unwrap();
        let attrs: queues::ConsumerAttrs =
            serde_json::from_value(deployed.resources["ApiJobsConsumer"].clone()).unwrap();
        let props: queues::ConsumerProps = serde_json::from_value(serde_json::json!({
            "queue": attrs.queue, "script": attrs.script
        }))
        .unwrap();
        let before = replace_consumer(&account);
        let error = Cloudflare::mock(server.uri())
            .account(ACCOUNT)
            .consumer_delete(spelter::Delete {
                reason: spelter::DeleteReason::Removed,
                identity: spelter::Identity {
                    stack: "web",
                    stage: "prod",
                    id: "ApiJobsConsumer",
                    instance: "original",
                    naming_id: None,
                },
                props: &props,
                attrs: Some(&attrs),
                expected: None,
                circle: &[],
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "the queue {} delivers through another consumer than the one planned. Plan again",
                attrs.queue
            )
        );
        let account = account.lock().unwrap();
        assert_eq!(account.consumers.values().next().unwrap().id, "replacement");
        assert_eq!(account.writes.len(), before);
    }

    #[tokio::test]
    async fn a_destroy_leaves_the_replacement_consumer_alone() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        prebuilt(
            app(&server, &state, |cx| {
                cx.add(Worker::new("Api").handler(jobs));
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        let before = replace_consumer(&account);
        let refusal = prebuilt(app(&server, &state, |_| {}).plan_destroy(&options))
            .await
            .unwrap_err()
            .to_string();
        let error = prebuilt(app(&server, &state, |_| {}).destroy(&options))
            .await
            .expect_err("destroy should be refused")
            .to_string();
        assert_eq!(error, refusal);
        let account = account.lock().unwrap();
        let queue = &account.queues.values().next().unwrap().name;
        let consumer = account.consumers.values().next().unwrap();
        assert_eq!(consumer.id, "replacement");
        assert!(
            error.contains(&consumer.id)
                && error.contains(queue)
                && error.contains("Api")
                && error.contains(&consumer.script),
            "{error}"
        );
        assert_eq!(account.writes.len(), before);
    }

    #[tokio::test]
    async fn a_change_to_how_a_queue_is_delivered_changes_only_its_consumer() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let deploy = |retries: u32| {
            app(&server, &state, move |cx| {
                cx.add(Worker::new("Api").handler(jobs).max_retries(retries));
            })
        };
        prebuilt(deploy(3).deploy(&options)).await.unwrap();
        let plan = prebuilt(deploy(5).plan(&options)).await.unwrap();
        assert_eq!(plan.change("Api").unwrap().action, Action::Noop, "{plan}");
        assert_eq!(
            plan.change("ApiJobsConsumer").unwrap().action,
            Action::Update,
            "{plan}"
        );
        let before = account.lock().unwrap().writes.len();
        prebuilt(deploy(5).deploy(&options)).await.unwrap();
        let account = account.lock().unwrap();
        let writes = &account.writes[before..];
        assert!(
            writes.iter().all(|write| write.contains("/consumers/")),
            "{writes:?}"
        );
        let consumer = account.consumers.values().next().unwrap();
        assert_eq!(consumer.settings["max_retries"], 5);
    }

    #[tokio::test]
    async fn two_workers_that_consume_one_queue_are_refused_before_anything_is_built() {
        let (server, account) = simulator::account().await;
        let error = app(&server, &MemoryState::new(), |cx| {
            cx.add(Worker::new("Api").handler(jobs));
            cx.add(Worker::new("Audit").handler(jobs));
        })
        .plan(&Options::stage("prod"))
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("the Workers Api and Audit both have a handler for the queue Jobs"),
            "{error}"
        );
        assert!(
            error.contains("give Audit's `.consumer_renamed_from(\"Api\")`"),
            "{error}"
        );
        assert!(!error.contains("claim the same physical object"), "{error}");

        let error = app(&server, &MemoryState::new(), |cx| {
            cx.add(Worker::new("Api").handler(jobs));
            cx.scope("team").add(Worker::new("Audit").handler(jobs));
        })
        .plan(&Options::stage("prod"))
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("the Workers Api and team/Audit both have a handler for the queue Jobs"),
            "{error}"
        );
        let account = account.lock().unwrap();
        assert!(account.writes.is_empty() && account.queues.is_empty());
    }

    #[tokio::test]
    async fn settings_cloudflare_does_not_take_are_refused_while_planning() {
        let (server, _account) = simulator::account().await;
        let error = prebuilt(
            app(&server, &MemoryState::new(), |cx| {
                cx.add(Worker::new("Api").handler(jobs).batch_size(500));
            })
            .plan(&Options::stage("prod")),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("batch_size") && error.contains("1 through 100"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_queue_held_by_another_worker_of_the_stack_says_which_and_what_to_write() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        prebuilt(
            app(&server, &state, |cx| {
                cx.add(Worker::new("Old").handler(jobs));
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        let before = account.lock().unwrap().writes.len();
        let renamed = || {
            app(&server, &state, |cx| {
                cx.add(Worker::new("New").handler(jobs));
            })
        };
        let mut adopting = options.clone();
        adopting.adopt = true;
        for options in [&options, &adopting] {
            let error = prebuilt(renamed().plan(options))
                .await
                .unwrap_err()
                .to_string();
            assert!(error.starts_with("NewJobsConsumer: the queue "), "{error}");
            assert!(
                error.contains("delivers to Old, a Worker of this stack"),
                "{error}"
            );
            assert!(error.contains("`.renamed_from(\"Old\")`"), "{error}");
            assert!(
                error.contains("`.consumer_renamed_from(\"Old\")`"),
                "{error}"
            );
            assert!(!error.contains("--adopt"), "{error}");
        }
        assert_eq!(account.lock().unwrap().writes.len(), before);
    }

    #[tokio::test]
    async fn a_consumer_put_in_place_for_another_worker_of_the_stack_is_never_taken() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let mut options = Options::stage("prod");
        let deploy = |retries: u32| {
            app(&server, &state, move |cx| {
                cx.add(Worker::new("Api").handler(jobs).max_retries(retries));
                cx.add(Worker::new("Other").handler(serve));
            })
        };
        prebuilt(deploy(3).deploy(&options)).await.unwrap();
        let before = {
            let mut account = account.lock().unwrap();
            let other = account
                .scripts
                .keys()
                .find(|script| script.contains("-other-"))
                .unwrap()
                .clone();
            let consumer = account.consumers.values_mut().next().unwrap();
            consumer.id = "replacement".into();
            consumer.script = other;
            account.writes.len()
        };
        for adopt in [false, true] {
            options.adopt = adopt;
            let error = prebuilt(deploy(5).plan(&options))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with("ApiJobsConsumer: its recorded object is gone and another is in its place: it already exists and is held by Other, a Worker of this stack.")
                    && error.contains("`.renamed_from(\"Other\")`")
                    && error.contains("`.consumer_renamed_from(\"Other\")`")
                    && error.ends_with("even when asked to adopt"),
                "{error}"
            );
            assert!(prebuilt(deploy(5).deploy(&options)).await.is_err());
        }
        assert_eq!(account.lock().unwrap().writes.len(), before);
        options.adopt = false;
        let removal = prebuilt(
            app(&server, &state, |cx| {
                cx.add(Worker::new("Other").handler(serve));
            })
            .plan(&options),
        )
        .await
        .unwrap();
        let change = removal.change("ApiJobsConsumer").unwrap();
        assert_eq!(change.action, Action::Forget, "{removal}");
    }

    #[derive(Clone, Copy, Debug)]
    enum Elsewhere {
        AnotherStack,
        AnotherStage,
        ByHand(&'static [&'static str]),
        NoWorker,
    }

    async fn delivered_elsewhere(
        server: &wiremock::MockServer,
        account: &std::sync::Mutex<simulator::Account>,
        state: &MemoryState,
        (elsewhere, recorded): (Elsewhere, bool),
    ) -> String {
        let prod = Options::stage("prod");
        prebuilt(
            app(server, state, |cx| {
                cx.add(Worker::new("Api").handler(jobs));
            })
            .deploy(&prod),
        )
        .await
        .unwrap();
        let made = |prefix: &str| {
            let account = account.lock().unwrap();
            let mut scripts = account.scripts.keys().filter(|s| s.starts_with(prefix));
            scripts.next().unwrap().clone()
        };
        let script = match elsewhere {
            Elsewhere::AnotherStack => {
                let shop = Stack::new("shop")
                    .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                    .state(MemoryState::new())
                    .program(|cx| async move {
                        cx.add(Worker::new("Theirs").handler(serve));
                        Ok(())
                    });
                prebuilt(shop.deploy(&prod)).await.unwrap();
                made("shop-theirs-prod-")
            }
            Elsewhere::AnotherStage => {
                let dev = app(server, &MemoryState::new(), |cx| {
                    cx.add(Worker::new("Other").handler(serve));
                });
                prebuilt(dev.deploy(&Options::stage("dev"))).await.unwrap();
                made("web-other-dev-")
            }
            Elsewhere::ByHand(tags) => {
                by_hand(account, tags);
                "by-hand".into()
            }
            Elsewhere::NoWorker => "no-worker".into(),
        };
        {
            let mut account = account.lock().unwrap();
            let consumer = account.consumers.values_mut().next().unwrap();
            consumer.id = "replacement".into();
            consumer.script = script.clone();
        }
        if !recorded {
            prebuilt(consuming(server, state).forget_state(&prod, "ApiJobsConsumer"))
                .await
                .unwrap();
        }
        script
    }

    fn by_hand(account: &std::sync::Mutex<simulator::Account>, tags: &[&str]) {
        account.lock().unwrap().scripts.insert(
            "by-hand".into(),
            simulator::Script {
                metadata: serde_json::json!({"tags": tags, "bindings": []}),
                ..simulator::Script::default()
            },
        );
    }

    fn consuming(server: &wiremock::MockServer, state: &MemoryState) -> spelter::App {
        app(server, state, |cx| {
            cx.add(Worker::new("Api").handler(jobs).max_retries(5));
        })
    }

    #[tokio::test]
    async fn a_consumer_of_a_worker_spelter_made_elsewhere_is_never_taken() {
        for elsewhere in [Elsewhere::AnotherStack, Elsewhere::AnotherStage] {
            for recorded in [true, false] {
                let (server, account) = simulator::account().await;
                let state = MemoryState::new();
                let script =
                    delivered_elsewhere(&server, &account, &state, (elsewhere, recorded)).await;
                let before = account.lock().unwrap().writes.len();
                for adopt in [true, false] {
                    let mut options = Options::stage("prod");
                    options.adopt = adopt;
                    let app = consuming(&server, &state);
                    let gone = if recorded {
                        "its recorded object is gone and another is in its place: "
                    } else {
                        ""
                    };
                    let expected = format!(
                        "ApiJobsConsumer: {gone}it already exists and is held by the owner of Worker {script}, and Spelter takes nothing from that holder, even when asked to adopt"
                    );
                    let planned = prebuilt(app.plan(&options)).await;
                    let refused = planned.err().map(|error| error.to_string());
                    assert_eq!(
                        refused.as_deref(),
                        Some(expected.as_str()),
                        "{elsewhere:?}, recorded {recorded}, adopt {adopt}"
                    );
                    let deployed = prebuilt(app.deploy(&options)).await;
                    let refused = deployed.err().map(|error| error.to_string());
                    assert_eq!(
                        refused.as_deref(),
                        Some(expected.as_str()),
                        "{elsewhere:?}, recorded {recorded}, adopt {adopt}"
                    );
                }
                let account = account.lock().unwrap();
                assert_eq!(account.writes.len(), before, "{elsewhere:?}");
                let consumer = account.consumers.values().next().unwrap();
                assert_eq!(consumer.id, "replacement");
                assert_eq!(consumer.script, script);
            }
        }
    }

    #[tokio::test]
    async fn a_write_that_meets_a_consumer_of_another_owners_worker_does_not_offer_adoption() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let elsewhere = (Elsewhere::AnotherStack, false);
        let theirs = delivered_elsewhere(&server, &account, &state, elsewhere).await;
        let (queue, script) = {
            let account = account.lock().unwrap();
            let queue = account.queues.values().next().unwrap().name.clone();
            let mut scripts = account.scripts.keys();
            let api = scripts.find(|s| s.starts_with("web-api-prod-")).unwrap();
            (queue, api.clone())
        };
        let props: queues::ConsumerProps =
            serde_json::from_value(serde_json::json!({"queue": queue, "script": script})).unwrap();
        let before = account.lock().unwrap().writes.len();
        let given = Default::default();
        for adopting in [false, true] {
            let error = Cloudflare::mock(server.uri())
                .account(ACCOUNT)
                .consumer_apply(spelter::Apply {
                    adopting,
                    unfinished: false,
                    protected: false,
                    identity: spelter::Identity {
                        stack: "web",
                        stage: "prod",
                        id: "ApiJobsConsumer",
                        instance: "next",
                        naming_id: None,
                    },
                    props: &props,
                    secrets: &(),
                    given: &given,
                    prior: None,
                    attrs: None,
                    expected: None,
                    changes: &spelter::Changes::default(),
                })
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "the consumer of the queue {queue} is held by the owner of Worker {theirs}, and Spelter takes nothing from that holder, even when asked to adopt"
                )
            );
        }
        let account = account.lock().unwrap();
        assert_eq!(account.writes.len(), before);
        assert_eq!(account.consumers.values().next().unwrap().script, theirs);
    }

    #[tokio::test]
    async fn a_consumer_of_a_worker_spelter_did_not_make_is_taken_only_with_adopt() {
        for elsewhere in [Elsewhere::ByHand(&[]), Elsewhere::NoWorker] {
            for recorded in [true, false] {
                let (server, account) = simulator::account().await;
                let state = MemoryState::new();
                delivered_elsewhere(&server, &account, &state, (elsewhere, recorded)).await;
                let before = account.lock().unwrap().writes.len();
                let app = consuming(&server, &state);
                let error = prebuilt(app.deploy(&Options::stage("prod")))
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.starts_with("ApiJobsConsumer: ")
                        && error.contains(
                            "it already exists and has no ownership record in this state;"
                        )
                        && error.ends_with(
                            "Only use cargo spelter deploy --adopt for an unmanaged object"
                        ),
                    "{elsewhere:?}, recorded {recorded}: {error}"
                );
                assert_eq!(account.lock().unwrap().writes.len(), before);
                let mut options = Options::stage("prod");
                options.adopt = true;
                prebuilt(app.deploy(&options)).await.unwrap();
                let account = account.lock().unwrap();
                let consumer = account.consumers.values().next().unwrap();
                assert_eq!(consumer.id, "replacement", "{elsewhere:?}");
                assert!(
                    consumer.script.starts_with("web-api-prod-"),
                    "{elsewhere:?}, recorded {recorded}: {}",
                    consumer.script
                );
            }
        }
    }

    #[tokio::test]
    async fn a_queue_moves_to_a_renamed_or_another_worker_without_a_gap() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let queue_id = || {
            account
                .lock()
                .unwrap()
                .queues
                .keys()
                .next()
                .unwrap()
                .clone()
        };
        prebuilt(
            app(&server, &state, |cx| {
                cx.add(Worker::new("Old").handler(jobs).batch_size(5));
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        let queue = queue_id();
        let consumer = account.lock().unwrap().consumers[&queue].clone();

        let before = account.lock().unwrap().writes.len();

        let renamed = prebuilt(
            app(&server, &state, |cx| {
                cx.add(
                    Worker::new("New")
                        .handler(jobs)
                        .batch_size(5)
                        .renamed_from("Old"),
                );
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        assert!(
            renamed
                .changes
                .iter()
                .all(|(id, action)| !id.contains("Consumer")
                    || matches!(action, Action::Noop | Action::Update)),
            "{:?}",
            renamed.changes
        );
        {
            let account = account.lock().unwrap();
            assert_eq!(account.consumers[&queue], consumer);
            assert!(
                account.writes[before..]
                    .iter()
                    .all(|write| !write.contains("/consumers")),
                "{:?}",
                &account.writes[before..]
            );
        }

        let before = account.lock().unwrap().writes.len();
        prebuilt(
            app(&server, &state, |cx| {
                cx.add(Worker::new("New").handler(super::serve));
                cx.add(
                    Worker::new("Next")
                        .handler(jobs)
                        .batch_size(5)
                        .consumer_renamed_from("New"),
                );
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        let account = account.lock().unwrap();
        let moved = &account.consumers[&queue];
        assert_eq!(moved.id, consumer.id, "the consumer was replaced");
        assert!(moved.script.contains("-next-"), "{}", moved.script);
        let consumer_writes: Vec<_> = account.writes[before..]
            .iter()
            .filter(|write| write.contains("/consumers"))
            .collect();
        assert_eq!(consumer_writes.len(), 1, "{consumer_writes:?}");
        assert!(consumer_writes[0].starts_with("PUT "));
    }

    #[tokio::test]
    async fn an_object_under_a_name_fixed_by_hand_is_not_taken_without_adoption() {
        #[derive(spelter::Bindings)]
        struct Reads {
            #[allow(dead_code)]
            notes: kv::Store<Notes>,
        }
        async fn read(_: &Reads, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }
        let (server, account) = simulator::account().await;
        account.lock().unwrap().kv.insert(
            "f".repeat(32),
            simulator::Kv {
                title: "hand-named-notes".into(),
                jurisdiction: None,
            },
        );
        let state = MemoryState::new();
        let program = |cx: Scope| {
            cx.add(Worker::new("Reader").handler(read));
        };
        let dir = module();
        std::fs::write(
            dir.path().join("index_bg.wasm"),
            crate::build::evidence(&<Reads as spelter::Bindings<Worker>>::CONTRACT),
        )
        .unwrap();
        let module = Artifact::from_path(dir.path()).unwrap();
        let error = crate::build::PREBUILT
            .scope(
                module.clone(),
                app(&server, &state, program).deploy(&Options::stage("prod")),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("--adopt"), "{error}");
        assert_eq!(account.lock().unwrap().kv.len(), 1);
        assert!(account.lock().unwrap().scripts.is_empty());
        let mut adopt = Options::stage("prod");
        adopt.adopt = true;
        crate::build::PREBUILT
            .scope(module.clone(), app(&server, &state, program).deploy(&adopt))
            .await
            .unwrap();
        crate::build::PREBUILT
            .scope(
                module,
                app(&server, &state, |_| {}).destroy(&Options::stage("prod")),
            )
            .await
            .unwrap();
        let account = account.lock().unwrap();
        assert!(account.kv.is_empty() && account.scripts.is_empty());
    }

    static GREETING: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

    spelter::vars! {
        pub Greeting: String = |_stack| GREETING.lock().unwrap().clone();
    }

    #[derive(spelter::Bindings)]
    struct GreetingDeps {
        #[allow(dead_code)]
        greeting: spelter::Var<Greeting>,
    }

    async fn greet(_deps: &GreetingDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn a_changed_variable_is_planned_with_its_value_and_uploaded() {
        let (server, account) = simulator::account().await;
        let dir = module();
        std::fs::write(
            dir.path().join("index_bg.wasm"),
            crate::build::evidence(&<GreetingDeps as spelter::Bindings<Worker>>::CONTRACT),
        )
        .unwrap();
        let module = Artifact::from_path(dir.path()).unwrap();
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let run = |deploy: bool| {
            let app = app(&server, &state, |cx: Scope| {
                cx.add(Worker::new("Greeter").handler(greet));
            });
            let module = module.clone();
            let options = options.clone();
            async move {
                crate::build::PREBUILT
                    .scope(module, async {
                        let plan = app.plan(&options).await.unwrap();
                        if deploy {
                            app.deploy(&options).await.unwrap();
                        }
                        plan
                    })
                    .await
            }
        };
        let text = |account: &simulator::Account| {
            let (_, script) = account.scripts.iter().next().unwrap();
            script.metadata["bindings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["name"] == "GREETING")
                .unwrap()["text"]
                .clone()
        };
        *GREETING.lock().unwrap() = "hello".into();
        run(true).await;
        assert_eq!(text(&account.lock().unwrap()), "hello");
        assert!(run(false).await.is_noop());

        *GREETING.lock().unwrap() = "good morning".into();
        let plan = run(true).await;
        let rendered = plan.to_string();
        assert_eq!(
            plan.change("Greeter").unwrap().action,
            Action::Update,
            "{rendered}"
        );
        assert!(
            rendered.contains("~ is given a different greeting (Cloudflare.Var)")
                && rendered.contains(r#""text":"good morning""#),
            "{rendered}"
        );
        assert_eq!(text(&account.lock().unwrap()), "good morning");
    }

    #[tokio::test]
    async fn a_service_binding_to_a_worker_without_http_is_refused_while_planning() {
        spelter::declare! {
            pub Backend: Worker<()> = Worker::new("Backend").handler(super::serve);
        }
        #[derive(spelter::Bindings)]
        struct Calls {
            #[allow(dead_code)]
            backend: worker::Service<Backend>,
        }
        async fn call(_: &Calls, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }
        let (server, _account) = simulator::account().await;
        let dir = module();
        std::fs::write(
            dir.path().join("index_bg.wasm"),
            crate::build::evidence(&<Calls as spelter::Bindings<Worker>>::CONTRACT),
        )
        .unwrap();
        let module = Artifact::from_path(dir.path()).unwrap();
        let plan = |bind: bool| {
            let program = move |cx: Scope| {
                let scope = if bind {
                    let quiet = cx.add(Worker::new("Quiet").handler(super::tick));
                    cx.scope("front").bind::<Backend>(&quiet)
                } else {
                    cx.scope("front")
                };
                scope.add(Worker::new("Front").handler(call));
            };
            let app = app(&server, &MemoryState::new(), program);
            let module = module.clone();
            async move {
                crate::build::PREBUILT
                    .scope(module, app.plan(&Options::stage("prod")))
                    .await
            }
        };
        plan(false).await.unwrap();
        let error = plan(true).await.unwrap_err().to_string();
        assert!(
            error.contains(
                "the service binding BACKEND calls the Worker Quiet, which has no HTTP handler"
            ),
            "{error}"
        );

        let app = app(&server, &MemoryState::new(), move |cx: Scope| {
            cx.add(Worker::new("Front").handler(call));
        });
        let document = app.document(&Options::stage("prod")).await.unwrap().write();
        let front = document["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|resource| resource["id"] == "Front")
            .unwrap();
        assert_eq!(
            front["given"]["backend"]["allow"],
            serde_json::json!([
                {"name": "BACKEND", "service": {"$ref": ["Backend", "name"]}, "type": "service"}
            ])
        );
    }

    #[tokio::test]
    async fn a_domain_routed_to_another_stacks_worker_is_never_taken() {
        let (server, account) = simulator::account().await;
        account
            .lock()
            .unwrap()
            .zones
            .insert("z".repeat(32), "example.com".into());
        let options = Options::stage("prod");
        prebuilt(
            app(&server, &MemoryState::new(), |cx| {
                cx.add(
                    Worker::new("Site")
                        .handler(super::serve)
                        .domain("example.com"),
                );
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        let before = account.lock().unwrap().writes.len();
        let other = Stack::new("other")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(MemoryState::new())
            .program(|cx| async move {
                cx.add(
                    Worker::new("Mine")
                        .handler(super::serve)
                        .domain("example.com"),
                );
                Ok(())
            });
        let mut adopting = options.clone();
        adopting.adopt = true;
        for options in [&options, &adopting] {
            let error = prebuilt(other.plan(options)).await.unwrap_err().to_string();
            assert!(
                error.contains(
                    "MineDomain: it already exists and is held by the owner of Worker web-site-"
                ) && error.contains("even when asked to adopt"),
                "{error}"
            );
        }
        assert_eq!(account.lock().unwrap().writes.len(), before);
    }

    fn with_zone(account: &std::sync::Mutex<simulator::Account>) {
        account
            .lock()
            .unwrap()
            .zones
            .insert("z".repeat(32), "example.com".into());
    }

    fn routed_to(account: &std::sync::Mutex<simulator::Account>) -> String {
        let account = account.lock().unwrap();
        let mut domains = account.domains.values();
        let (hostname, script, _) = domains.next().unwrap();
        assert_eq!(hostname, "example.com");
        assert!(domains.next().is_none());
        script.clone()
    }

    #[tokio::test]
    async fn a_kept_domain_moves_to_another_worker_of_the_stack_with_adopt() {
        let (server, account) = simulator::account().await;
        with_zone(&account);
        let state = MemoryState::new();
        let program = |step: u8| {
            app(&server, &state, move |cx| {
                let cx = cx.with_removal_policy(spelter::RemovalPolicy::Retain);
                let a = Worker::new("A").handler(super::serve);
                let b = Worker::new("B").handler(super::serve);
                match step {
                    0 => cx.add(a.domain("example.com")),
                    1 => {
                        cx.add(a);
                        cx.add(b)
                    }
                    _ => cx.add(b.domain("example.com")),
                };
            })
        };
        let options = Options::stage("prod");
        prebuilt(program(0).deploy(&options)).await.unwrap();
        prebuilt(program(1).deploy(&options)).await.unwrap();
        let kept = routed_to(&account);
        assert!(kept.starts_with("web-a-prod-"), "{kept}");

        let before = account.lock().unwrap().writes.len();
        let error = prebuilt(program(2).deploy(&options))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "BDomain: it already exists and has no ownership record in this state;"
            ) && !error.contains("held by"),
            "{error}"
        );
        assert_eq!(account.lock().unwrap().writes.len(), before);

        let mut adopting = options.clone();
        adopting.adopt = true;
        let moved = prebuilt(program(2).deploy(&adopting)).await;
        let refused = moved.err().map(|error| error.to_string());
        assert_eq!(refused, None);
        let routed = routed_to(&account);
        assert!(routed.starts_with("web-b-prod-"), "{routed}");
        assert!(account.lock().unwrap().scripts.contains_key(&kept));
    }

    #[tokio::test]
    async fn a_domain_routed_to_a_worker_of_another_stage_is_never_taken() {
        let (server, account) = simulator::account().await;
        with_zone(&account);
        let site = |id: &'static str| {
            app(&server, &MemoryState::new(), move |cx| {
                cx.add(Worker::new(id).handler(super::serve).domain("example.com"));
            })
        };
        prebuilt(site("Site").deploy(&Options::stage("dev")))
            .await
            .unwrap();
        let dev = routed_to(&account);
        assert!(dev.starts_with("web-site-dev-"), "{dev}");
        let before = account.lock().unwrap().writes.len();
        for adopt in [false, true] {
            let mut options = Options::stage("prod");
            options.adopt = adopt;
            let error = prebuilt(site("Site").plan(&options))
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                format!(
                    "SiteDomain: it already exists and is held by the owner of Worker {dev}, and Spelter takes nothing from that holder, even when asked to adopt"
                )
            );
        }
        assert_eq!(account.lock().unwrap().writes.len(), before);
        assert_eq!(routed_to(&account), dev);
    }

    #[tokio::test]
    async fn a_domain_routed_to_a_worker_made_by_hand_is_taken_only_with_adopt() {
        let (server, account) = simulator::account().await;
        with_zone(&account);
        {
            let mut account = account.lock().unwrap();
            account.scripts.insert(
                "by-hand".into(),
                simulator::Script {
                    metadata: serde_json::json!({"tags": [], "bindings": []}),
                    ..simulator::Script::default()
                },
            );
            account.domains.insert(
                "d".repeat(32),
                ("example.com".into(), "by-hand".into(), "z".repeat(32)),
            );
        }
        let state = MemoryState::new();
        let site = || {
            app(&server, &state, |cx| {
                cx.add(
                    Worker::new("Site")
                        .handler(super::serve)
                        .domain("example.com"),
                );
            })
        };
        let error = prebuilt(site().deploy(&Options::stage("prod")))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "SiteDomain: it already exists and has no ownership record in this state;"
            ),
            "{error}"
        );
        assert_eq!(routed_to(&account), "by-hand");
        let mut adopting = Options::stage("prod");
        adopting.adopt = true;
        prebuilt(site().deploy(&adopting)).await.unwrap();
        let routed = routed_to(&account);
        assert!(routed.starts_with("web-site-prod-"), "{routed}");
    }

    fn written(account: &std::sync::Mutex<simulator::Account>) -> usize {
        account.lock().unwrap().writes.len()
    }

    fn script(account: &std::sync::Mutex<simulator::Account>, prefix: &str) -> String {
        let account = account.lock().unwrap();
        let mut scripts = account.scripts.keys().filter(|s| s.starts_with(prefix));
        scripts.next().unwrap().clone()
    }

    #[tokio::test]
    async fn a_worker_made_before_its_marks_gets_them_through_the_planned_upgrade() {
        let (server, account) = simulator::account().await;
        with_zone(&account);
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = |site: bool| {
            app(&server, &state, move |cx| {
                cx.add(Worker::new("Api").handler(serve));
                cx.add(Worker::new("Work").handler(jobs));
                if site {
                    cx.add(Worker::new("Site").handler(serve).domain("example.com"));
                }
            })
        };
        prebuilt(program(false).deploy(&options)).await.unwrap();
        let api = script(&account, "web-api-prod-");
        let owner_only = {
            let mut held = account.lock().unwrap();
            let tags = &mut held.scripts.get_mut(&api).unwrap().metadata["tags"];
            let mut owner = tags.as_array().unwrap().clone();
            owner.retain(|tag| tag.as_str().unwrap().starts_with("spelter-owner-"));
            *tags = serde_json::json!(owner);
            tags.clone()
        };
        let rows = program(false).resources(&options).await.unwrap();
        let mut row = serde_json::to_value(rows.iter().find(|row| row.id() == "Api")).unwrap();
        row["current"].as_object_mut().unwrap().remove("version");
        let row: spelter::Row = serde_json::from_value(row).unwrap();
        let lock = spelter::StateStore::lock(&state, "web", "prod")
            .await
            .unwrap();
        lock.put(&row).await.unwrap();
        drop(lock);

        assert_eq!(program(false).drift(&options).await.unwrap().exit_code(), 0);
        let plan = prebuilt(program(false).plan(&options)).await.unwrap();
        let upgrade = plan.change("Api").unwrap();
        assert_eq!(
            (upgrade.action, upgrade.adopting),
            (Action::Update, false),
            "{plan}"
        );
        assert!(
            plan.to_string().contains(
                "\n    writes its stack, stage and ID tags, and uploads nothing when its code did not change\n"
            ),
            "{plan}"
        );
        assert!(
            plan.changes
                .iter()
                .all(|change| change.id == "Api" || change.action == Action::Noop),
            "{plan}"
        );

        account.lock().unwrap().domains.insert(
            "d".repeat(32),
            ("example.com".into(), api.clone(), "z".repeat(32)),
        );
        let delivery = {
            let mut held = account.lock().unwrap();
            let consumer = held.consumers.values_mut().next().unwrap();
            let delivery = consumer.clone();
            consumer.id = "replacement".into();
            consumer.script = api.clone();
            delivery
        };
        let before = written(&account);
        for adopt in [false, true] {
            let mut options = options.clone();
            options.adopt = adopt;
            options.force = true;
            let refused = prebuilt(program(false).plan(&options))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                refused.starts_with("WorkJobsConsumer: its recorded object is gone and another is in its place: it already exists and is held by Api, a Worker of this stack.")
                    && refused.contains("`.renamed_from(\"Api\")`"),
                "{refused}"
            );
        }
        *account
            .lock()
            .unwrap()
            .consumers
            .values_mut()
            .next()
            .unwrap() = delivery;
        let refused = prebuilt(program(true).plan(&options))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.starts_with(
                "SiteDomain: it already exists and has no ownership record in this state;"
            ),
            "{refused}"
        );
        let mut adopting = options.clone();
        adopting.adopt = true;
        let plan = prebuilt(program(true).plan(&adopting)).await.unwrap();
        assert!(plan.change("SiteDomain").unwrap().adopting, "{plan}");
        assert_eq!(written(&account), before);
        assert_eq!(
            account.lock().unwrap().scripts[&api].metadata["tags"],
            owner_only
        );

        prebuilt(program(false).deploy(&options)).await.unwrap();
        let writes = account.lock().unwrap().writes[before..].to_vec();
        assert_eq!(writes, [format!("PATCH workers/workers/{api}")]);
        let tags = account.lock().unwrap().scripts[&api].metadata["tags"].clone();
        assert_eq!(tags.as_array().unwrap().len(), 4, "{tags}");
        assert!(
            tags.as_array()
                .unwrap()
                .contains(&serde_json::json!("spelter-id-Api"))
        );
        assert!(
            prebuilt(program(false).plan(&options))
                .await
                .unwrap()
                .is_noop()
        );
        let error = prebuilt(program(true).plan(&options))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "SiteDomain: it already exists and has no ownership record in this state;"
            ),
            "{error}"
        );
    }

    fn made_before_the_marks(account: &std::sync::Mutex<simulator::Account>, script: &str) {
        let mut held = account.lock().unwrap();
        let tags = &mut held.scripts.get_mut(script).unwrap().metadata["tags"];
        let mut owner = tags.as_array().unwrap().clone();
        owner.retain(|tag| tag.as_str().unwrap().starts_with("spelter-owner-"));
        *tags = serde_json::json!(owner);
    }

    #[tokio::test]
    async fn a_worker_whose_mark_would_not_fit_a_tag_is_refused_while_planning() {
        let (server, account) = simulator::account().await;
        let named = |id: String| {
            app(&server, &MemoryState::new(), move |cx| {
                cx.add(Worker::new(id.clone()).handler(serve));
            })
        };
        let prod = Options::stage("prod");
        prebuilt(named("a".repeat(1013)).plan(&prod)).await.unwrap();
        let error = prebuilt(named("a".repeat(1014)).plan(&prod))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.ends_with(
                ": the Worker's ID tag would be 1025 bytes, and Cloudflare allows at most 1024. Choose a shorter ID"
            ),
            "{error}"
        );
        let error = prebuilt(named("Api".into()).plan(&Options::stage("s".repeat(1011))))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.ends_with(
                "Api: the Worker's stage name tag would be 1025 bytes, and Cloudflare allows at most 1024. Choose a shorter stage name"
            ),
            "{error}"
        );
        assert!(account.lock().unwrap().writes.is_empty());
    }

    #[tokio::test]
    async fn a_worker_whose_tags_read_as_null_is_one_made_by_hand() {
        let (server, account) = simulator::account().await;
        with_zone(&account);
        {
            let mut held = account.lock().unwrap();
            held.scripts.insert(
                "by-hand".into(),
                simulator::Script {
                    metadata: serde_json::json!({"tags": null, "bindings": []}),
                    ..simulator::Script::default()
                },
            );
            held.domains.insert(
                "d".repeat(32),
                ("example.com".into(), "by-hand".into(), "z".repeat(32)),
            );
        }
        let site = app(&server, &MemoryState::new(), |cx| {
            cx.add(
                Worker::new("Site")
                    .handler(super::serve)
                    .domain("example.com"),
            );
        });
        let error = prebuilt(site.plan(&Options::stage("prod")))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "SiteDomain: it already exists and has no ownership record in this state;"
            ),
            "{error}"
        );
        let mut adopting = Options::stage("prod");
        adopting.adopt = true;
        assert!(
            prebuilt(site.plan(&adopting))
                .await
                .unwrap()
                .change("SiteDomain")
                .unwrap()
                .adopting
        );
    }

    #[tokio::test]
    async fn an_apply_reads_its_workers_tags_once() {
        use spelter::futures::future::BoxFuture;
        struct Applying(std::sync::Arc<std::sync::Mutex<simulator::Account>>);
        impl spelter::Approver for Applying {
            fn plan<'a>(&'a self, _: &'a spelter::Plan) -> BoxFuture<'a, bool> {
                self.0.lock().unwrap().reads.clear();
                Box::pin(async { true })
            }
            fn amendment<'a>(&'a self, _: spelter::Amendment<'a>) -> BoxFuture<'a, bool> {
                Box::pin(async { false })
            }
        }
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let api = |cpu: u32| {
            app(&server, &state, move |cx| {
                cx.add(Worker::new("Api").handler(serve).cpu_ms(cpu));
            })
        };
        prebuilt(api(10).deploy(&options)).await.unwrap();
        let script = script(&account, "web-api-prod-");
        let worker = format!("workers/workers/{script}");
        let applying = Applying(account.clone());
        let reads = || {
            let held = account.lock().unwrap();
            let count = held.reads.iter().filter(|read| **read == worker).count();
            (count, held.reads.clone())
        };

        let before = written(&account);
        let app = api(20);
        prebuilt(app.deploy_with(&options, &spelter::Silent, &applying))
            .await
            .unwrap();
        let writes = account.lock().unwrap().writes[before..].to_vec();
        assert!(
            writes.contains(&format!("PUT workers/scripts/{script}")),
            "{writes:?}"
        );
        let (count, all) = reads();
        assert_eq!(
            count, 3,
            "observed, read before the write, checked after: {all:#?}"
        );

        made_before_the_marks(&account, &script);
        let rows = api(20).resources(&options).await.unwrap();
        let mut row = serde_json::to_value(&rows[0]).unwrap();
        row["current"].as_object_mut().unwrap().remove("version");
        let row: spelter::Row = serde_json::from_value(row).unwrap();
        let lock = spelter::StateStore::lock(&state, "web", "prod")
            .await
            .unwrap();
        lock.put(&row).await.unwrap();
        drop(lock);
        let before = written(&account);
        let app = api(20);
        prebuilt(app.deploy_with(&options, &spelter::Silent, &applying))
            .await
            .unwrap();
        assert_eq!(
            account.lock().unwrap().writes[before..],
            [format!("PATCH {worker}")]
        );
        let (count, all) = reads();
        assert_eq!(
            count, 3,
            "observed, read before the write, checked after: {all:#?}"
        );
    }

    #[tokio::test]
    async fn tags_that_are_not_spelters_stay_on_every_write() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let api = |cpu: u32| {
            app(&server, &state, move |cx| {
                cx.add(Worker::new("Api").handler(serve).cpu_ms(cpu));
            })
        };
        prebuilt(api(10).deploy(&options)).await.unwrap();
        let script = script(&account, "web-api-prod-");
        let tags = || -> Vec<String> {
            let held = account.lock().unwrap();
            let mut tags: Vec<String> =
                serde_json::from_value(held.scripts[&script].metadata["tags"].clone()).unwrap();
            tags.sort();
            tags
        };
        let add = |extra: &[&str]| {
            let mut held = account.lock().unwrap();
            let tags = &mut held.scripts.get_mut(&script).unwrap().metadata["tags"];
            tags.as_array_mut()
                .unwrap()
                .extend(extra.iter().map(|tag| serde_json::json!(tag)));
        };
        let theirs = |tags: Vec<String>| -> Vec<String> {
            tags.into_iter()
                .filter(|tag| !tag.starts_with("spelter-"))
                .collect()
        };

        add(&["team-a", "cost-1"]);
        prebuilt(api(20).deploy(&options)).await.unwrap();
        assert_eq!(theirs(tags()), ["cost-1", "team-a"]);
        assert_eq!(tags().len(), 6, "{:?}", tags());

        made_before_the_marks(&account, &script);
        add(&["team-a", "cost-1"]);
        let rows = api(20).resources(&options).await.unwrap();
        let mut row = serde_json::to_value(&rows[0]).unwrap();
        row["current"].as_object_mut().unwrap().remove("version");
        let row: spelter::Row = serde_json::from_value(row).unwrap();
        let lock = spelter::StateStore::lock(&state, "web", "prod")
            .await
            .unwrap();
        lock.put(&row).await.unwrap();
        drop(lock);
        let before = written(&account);
        prebuilt(api(20).deploy(&options)).await.unwrap();
        assert_eq!(
            account.lock().unwrap().writes[before..],
            [format!("PATCH workers/workers/{script}")]
        );
        assert_eq!(theirs(tags()), ["cost-1", "team-a"]);
        assert_eq!(tags().len(), 6, "{:?}", tags());

        add(&["a", "b", "c", "d", "e"]);
        let before = written(&account);
        let error = prebuilt(api(30).deploy(&options))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!(
                "Api: Worker {script} carries 7 tags that are not Spelter's, and Cloudflare allows ten with Spelter's four. Remove 1 of them"
            )
        );
        assert_eq!(written(&account), before);
    }

    #[tokio::test]
    async fn review_an_old_worker_kept_and_forgotten_still_gives_its_domain_with_adopt() {
        let (server, account) = simulator::account().await;
        with_zone(&account);
        let state = MemoryState::new();
        let program = |step: u8| {
            app(&server, &state, move |cx| {
                let cx = cx.with_removal_policy(spelter::RemovalPolicy::Retain);
                match step {
                    0 => {
                        cx.add(Worker::new("A").handler(super::serve).domain("example.com"));
                    }
                    1 => {}
                    _ => {
                        cx.add(Worker::new("B").handler(super::serve).domain("example.com"));
                    }
                }
            })
        };
        let options = Options::stage("prod");
        prebuilt(program(0).deploy(&options)).await.unwrap();
        prebuilt(program(1).deploy(&options)).await.unwrap();
        let kept = routed_to(&account);
        {
            let mut held = account.lock().unwrap();
            let tags = &mut held.scripts.get_mut(&kept).unwrap().metadata["tags"];
            let mut owner = tags.as_array().unwrap().clone();
            owner.retain(|tag| tag.as_str().unwrap().starts_with("spelter-owner-"));
            *tags = serde_json::json!(owner);
        }
        let mut adopting = options.clone();
        adopting.adopt = true;
        let moved = prebuilt(program(2).deploy(&adopting)).await;
        assert_eq!(moved.err().map(|error| error.to_string()), None);
    }

    #[tokio::test]
    async fn an_old_worker_of_the_stack_holding_a_queue_is_named_with_what_to_write() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let deploy = |retries: u32| {
            app(&server, &state, move |cx| {
                cx.add(Worker::new("Api").handler(jobs).max_retries(retries));
                cx.add(Worker::new("Other").handler(serve));
            })
        };
        prebuilt(deploy(3).deploy(&Options::stage("prod")))
            .await
            .unwrap();
        let other = script(&account, "web-other-prod-");
        made_before_the_marks(&account, &other);
        {
            let mut held = account.lock().unwrap();
            let consumer = held.consumers.values_mut().next().unwrap();
            consumer.id = "replacement".into();
            consumer.script = other;
        }
        let before = written(&account);
        for adopt in [false, true] {
            let mut options = Options::stage("prod");
            options.adopt = adopt;
            let error = prebuilt(deploy(5).plan(&options))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with("ApiJobsConsumer: its recorded object is gone and another is in its place: it already exists and is held by Other, a Worker of this stack.")
                    && error.contains("`.renamed_from(\"Other\")`")
                    && error.contains("`.consumer_renamed_from(\"Other\")`"),
                "{error}"
            );
        }
        assert_eq!(written(&account), before);
    }

    #[tokio::test]
    async fn an_old_worker_spelter_made_elsewhere_is_never_taken() {
        for elsewhere in [Elsewhere::AnotherStack, Elsewhere::AnotherStage] {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let script = delivered_elsewhere(&server, &account, &state, (elsewhere, true)).await;
            made_before_the_marks(&account, &script);
            for adopt in [false, true] {
                let mut options = Options::stage("prod");
                options.adopt = adopt;
                let planned = prebuilt(consuming(&server, &state).plan(&options)).await;
                assert_eq!(
                    planned.err().map(|error| error.to_string()),
                    Some(format!(
                        "ApiJobsConsumer: its recorded object is gone and another is in its place: it already exists and is held by the owner of Worker {script}, and Spelter takes nothing from that holder, even when asked to adopt"
                    )),
                    "{elsewhere:?}, adopt {adopt}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_domain_kept_on_a_renamed_worker_moves_only_with_adopt() {
        let (server, account) = simulator::account().await;
        with_zone(&account);
        let state = MemoryState::new();
        let program = |step: u8| {
            app(&server, &state, move |cx| {
                let cx = cx.with_removal_policy(spelter::RemovalPolicy::Retain);
                let new = Worker::new("New").handler(super::serve);
                match step {
                    0 => cx.add(
                        Worker::new("Old")
                            .handler(super::serve)
                            .domain("example.com"),
                    ),
                    1 => cx.add(new.domain("example.com").renamed_from("Old")),
                    2 => cx.add(new),
                    _ => {
                        cx.add(new);
                        cx.add(
                            Worker::new("Other")
                                .handler(super::serve)
                                .domain("example.com"),
                        )
                    }
                };
            })
        };
        let options = Options::stage("prod");
        for step in 0..3 {
            prebuilt(program(step).deploy(&options)).await.unwrap();
        }
        let kept = routed_to(&account);
        assert!(kept.starts_with("web-old-prod-"), "{kept}");

        let before = written(&account);
        let error = prebuilt(program(3).deploy(&options))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "OtherDomain: it already exists and has no ownership record in this state;"
            ) && !error.contains("held by"),
            "{error}"
        );
        assert_eq!(written(&account), before);
        let mut adopting = options.clone();
        adopting.adopt = true;
        let moved = prebuilt(program(3).deploy(&adopting)).await;
        assert_eq!(moved.err().map(|error| error.to_string()), None);
        let routed = routed_to(&account);
        assert!(routed.starts_with("web-other-prod-"), "{routed}");
    }

    #[tokio::test]
    async fn a_queue_held_by_a_renamed_worker_names_it_by_its_id() {
        for recorded in [false, true] {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let options = Options::stage("prod");
            let deploy = async |program: fn(Scope)| {
                let app = app(&server, &state, program);
                prebuilt(app.deploy(&options)).await
            };
            let (program, says): (fn(Scope), _) = if recorded {
                deploy(|cx| {
                    cx.add(Worker::new("Api").handler(jobs));
                    cx.add(Worker::new("Old").handler(serve));
                })
                .await
                .unwrap();
                deploy(|cx| {
                    cx.add(Worker::new("Api").handler(jobs));
                    cx.add(Worker::new("New").handler(serve).renamed_from("Old"));
                })
                .await
                .unwrap();
                let new = script(&account, "web-old-prod-");
                let mut held = account.lock().unwrap();
                let consumer = held.consumers.values_mut().next().unwrap();
                consumer.id = "replacement".into();
                consumer.script = new;
                let program: fn(Scope) = |cx| {
                    cx.add(Worker::new("Api").handler(jobs).max_retries(5));
                    cx.add(Worker::new("New").handler(serve));
                };
                (
                    program,
                    "ApiJobsConsumer: its recorded object is gone and another is in its place: it already exists and is held by New, a Worker of this stack.",
                )
            } else {
                deploy(|cx| {
                    cx.add(Worker::new("Old").handler(jobs));
                })
                .await
                .unwrap();
                deploy(|cx| {
                    cx.add(Worker::new("New").handler(jobs).renamed_from("Old"));
                })
                .await
                .unwrap();
                let program: fn(Scope) = |cx| {
                    cx.add(Worker::new("New").handler(serve));
                    cx.add(Worker::new("Other").handler(jobs));
                };
                (program, "OtherJobsConsumer: the queue web-jobs-prod-")
            };
            let before = written(&account);
            for adopt in [false, true] {
                let mut options = options.clone();
                options.adopt = adopt;
                let error = prebuilt(app(&server, &state, program).plan(&options))
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(error.starts_with(says), "{error}");
                assert!(
                    error.contains("New, a Worker of this stack")
                        && error.contains("`.renamed_from(\"New\")`")
                        && error.contains("`.consumer_renamed_from(\"New\")`"),
                    "{error}"
                );
            }
            assert_eq!(written(&account), before, "recorded {recorded}");
        }
    }

    #[tokio::test]
    async fn a_domain_kept_on_a_worker_kept_and_forgotten_moves_with_adopt() {
        let (server, account) = simulator::account().await;
        with_zone(&account);
        let state = MemoryState::new();
        let program = |step: u8| {
            app(&server, &state, move |cx| {
                let cx = cx.with_removal_policy(spelter::RemovalPolicy::Retain);
                match step {
                    0 => {
                        cx.add(Worker::new("A").handler(super::serve).domain("example.com"));
                    }
                    1 => {}
                    _ => {
                        cx.add(Worker::new("B").handler(super::serve).domain("example.com"));
                    }
                }
            })
        };
        let options = Options::stage("prod");
        prebuilt(program(0).deploy(&options)).await.unwrap();
        prebuilt(program(1).deploy(&options)).await.unwrap();
        assert!(program(1).resources(&options).await.unwrap().is_empty());
        let kept = routed_to(&account);
        assert!(kept.starts_with("web-a-prod-"), "{kept}");

        let error = prebuilt(program(2).deploy(&options))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "BDomain: it already exists and has no ownership record in this state;"
            ),
            "{error}"
        );
        let mut adopting = options.clone();
        adopting.adopt = true;
        prebuilt(program(2).deploy(&adopting)).await.unwrap();
        let routed = routed_to(&account);
        assert!(routed.starts_with("web-b-prod-"), "{routed}");
        assert!(account.lock().unwrap().scripts.contains_key(&kept));
    }

    #[tokio::test]
    async fn a_worker_whose_marks_do_not_show_it_this_stages_is_never_taken() {
        let unshown: [&'static [&'static str]; 2] = [
            &[
                "spelter-owner-a",
                "spelter-owner-b",
                "spelter-stack-web",
                "spelter-stage-prod",
                "spelter-id-Api",
            ],
            &["spelter-stack-web"],
        ];
        let held = "it already exists and is held by the owner of Worker by-hand, and Spelter takes nothing from that holder, even when asked to adopt";
        for tags in unshown {
            for recorded in [true, false] {
                let (server, account) = simulator::account().await;
                let state = MemoryState::new();
                let elsewhere = (Elsewhere::ByHand(tags), recorded);
                delivered_elsewhere(&server, &account, &state, elsewhere).await;
                let gone = if recorded {
                    "its recorded object is gone and another is in its place: "
                } else {
                    ""
                };
                for adopt in [false, true] {
                    let mut options = Options::stage("prod");
                    options.adopt = adopt;
                    let planned = prebuilt(consuming(&server, &state).plan(&options)).await;
                    assert_eq!(
                        planned.err().map(|error| error.to_string()),
                        Some(format!("ApiJobsConsumer: {gone}{held}")),
                        "{tags:?}, recorded {recorded}, adopt {adopt}"
                    );
                }
            }

            let (server, account) = simulator::account().await;
            with_zone(&account);
            by_hand(&account, tags);
            account.lock().unwrap().domains.insert(
                "d".repeat(32),
                ("example.com".into(), "by-hand".into(), "z".repeat(32)),
            );
            let site = app(&server, &MemoryState::new(), |cx| {
                cx.add(
                    Worker::new("Site")
                        .handler(super::serve)
                        .domain("example.com"),
                );
            });
            for adopt in [false, true] {
                let mut options = Options::stage("prod");
                options.adopt = adopt;
                let planned = prebuilt(site.plan(&options)).await;
                assert_eq!(
                    planned.err().map(|error| error.to_string()),
                    Some(format!("SiteDomain: {held}")),
                    "{tags:?}, adopt {adopt}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_domain_is_renamed_and_retained_with_its_worker() {
        let (server, account) = simulator::account().await;
        account
            .lock()
            .unwrap()
            .zones
            .insert("z".repeat(32), "example.com".into());
        let state = MemoryState::new();
        let options = Options::stage("prod");
        prebuilt(
            app(&server, &state, |cx| {
                cx.add(
                    Worker::new("Site")
                        .handler(super::serve)
                        .domain("example.com"),
                );
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        let plan = prebuilt(
            app(&server, &state, |cx| {
                cx.with_removal_policy(spelter::RemovalPolicy::Retain).add(
                    Worker::new("Web")
                        .handler(super::serve)
                        .domain("example.com")
                        .renamed_from("Site"),
                );
            })
            .plan(&options),
        )
        .await
        .unwrap();
        let domain = plan.change("WebDomain").unwrap();
        assert_eq!(domain.renamed_from.as_deref(), Some("SiteDomain"));
        assert_eq!(domain.on_removal, Some(spelter_core::OnRemoval::Retain));
        prebuilt(
            app(&server, &state, |cx| {
                cx.with_removal_policy(spelter::RemovalPolicy::Retain).add(
                    Worker::new("Web")
                        .handler(super::serve)
                        .domain("example.com")
                        .renamed_from("Site"),
                );
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        let removed = prebuilt(app(&server, &state, |_| {}).deploy(&options))
            .await
            .unwrap();
        assert!(
            removed
                .changes
                .contains(&("WebDomain".to_owned(), Action::Forget)),
            "{:?}",
            removed.changes
        );
        let account = account.lock().unwrap();
        assert_eq!(account.domains.len(), 1);
        assert_eq!(account.scripts.len(), 1);
    }
}

#[tokio::test]
async fn a_plan_says_what_deleting_a_store_loses() {
    use crate::{d1, kv, queues, r2, vectorize};

    let (server, _account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |second: bool| {
        Stack::new("stores")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let notes = kv::Namespace::new("Notes");
                cx.add(if second {
                    notes.jurisdiction("eu")
                } else {
                    notes
                });
                if !second {
                    cx.add(r2::Bucket::new("Files"));
                    cx.add(d1::Database::new("Orders"));
                    cx.add(queues::Queue::<String>::new("Jobs"));
                    cx.add(vectorize::Index::new(
                        "Docs",
                        2u32,
                        vectorize::Metric::Cosine,
                    ));
                }
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(false).deploy(&options).await.unwrap();
    let plan = app(true).plan(&options).await.unwrap();
    let loses = |id: &str| {
        let change = plan.change(id).unwrap();
        change.lines.iter().find_map(|line| match line {
            spelter::Line::Goes {
                what: spelter::Gone::Loses(what),
                ..
            } => Some(what.clone()),
            _ => None,
        })
    };
    assert_eq!(plan.change("Notes").unwrap().action, Action::Replace);
    assert_eq!(loses("Notes").as_deref(), Some("every key and value in it"));
    assert_eq!(plan.change("Orders").unwrap().action, Action::Delete);
    assert_eq!(
        loses("Orders").as_deref(),
        Some("every table and row in it")
    );
    assert_eq!(
        loses("Jobs").as_deref(),
        Some("every message in it not yet delivered")
    );
    assert_eq!(loses("Docs").as_deref(), Some("every vector in it"));
    assert_eq!(loses("Files"), None);

    let text = plan.render(false);
    let lines: Vec<&str> = text.lines().collect();
    let under = |heading: &str| {
        let at = lines
            .iter()
            .position(|line| line.starts_with(heading))
            .unwrap_or_else(|| panic!("{heading} in {text}"));
        lines[at + 1..]
            .iter()
            .take_while(|line| line.starts_with("    "))
            .copied()
            .collect::<Vec<_>>()
    };
    let replaced = under("± Notes");
    let at = replaced
        .iter()
        .position(|line| line.starts_with("    delete after deployment"))
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(
        replaced[at + 1],
        "    this also deletes every key and value in it; none of it is copied to the replacement",
        "{text}"
    );
    assert!(
        under("- Orders").contains(&"    this also deletes every table and row in it"),
        "{text}"
    );
    assert!(
        !under("- Files")
            .iter()
            .any(|line| line.contains("this also deletes")),
        "{text}"
    );
}

mod recreated {
    use spelter::prelude::*;
    use spelter::{Action, MemoryState, Options, StateStore};

    use super::{Cloudflare, simulator};
    use crate::{kv, r2, vectorize};

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        class: r2::StorageClass,
    ) -> spelter::App {
        Stack::new("stores")
            .provide(Cloudflare::mock(server.uri()).account(simulator::ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(r2::Bucket::new("Files").storage_class(class));
                cx.add(
                    r2::Bucket::new("Logs")
                        .name("hand-logs")
                        .storage_class(class),
                );
                cx.add(vectorize::Index::new(
                    "Docs",
                    2u32,
                    vectorize::Metric::Cosine,
                ));
                cx.add(
                    vectorize::Index::new("Notes", 2u32, vectorize::Metric::Cosine)
                        .name("hand-notes"),
                );
                Ok(())
            })
    }

    #[tokio::test]
    async fn a_bucket_deletion_racing_a_replacement_refuses_and_deletes_nothing() {
        let (server, account) = simulator::account().await;
        let deployed = app(&server, &MemoryState::new(), r2::StorageClass::Standard)
            .deploy(&Options::stage("prod"))
            .await
            .unwrap();
        let attrs: r2::BucketAttrs =
            serde_json::from_value(deployed.resources["Logs"].clone()).unwrap();
        let props: <r2::Bucket as spelter::Resource>::Props =
            serde_json::from_value(serde_json::json!({ "name": "hand-logs" })).unwrap();
        let writes = {
            let mut account = account.lock().unwrap();
            let created = account.now();
            account.buckets.get_mut("hand-logs").unwrap().created = created;
            account.writes.len()
        };
        let error = Cloudflare::mock(server.uri())
            .account(simulator::ACCOUNT)
            .remote_delete::<r2::Bucket>(spelter::Delete {
                reason: spelter::DeleteReason::Removed,
                identity: spelter::Identity {
                    stack: "stores",
                    stage: "prod",
                    id: "Logs",
                    instance: "original",
                    naming_id: None,
                },
                props: &props,
                attrs: Some(&attrs),
                expected: None,
                circle: &[],
            })
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .ends_with("hand-logs changed since it was planned. Plan again"),
            "{error}"
        );
        let account = account.lock().unwrap();
        assert!(account.buckets.contains_key("hand-logs"));
        assert_eq!(account.writes.len(), writes);
    }

    #[tokio::test]
    async fn a_kv_namespace_made_again_under_its_generated_name_needs_adopt_and_a_destroy_leaves_it()
     {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let app = || {
            Stack::new("stores")
                .provide(Cloudflare::mock(server.uri()).account(simulator::ACCOUNT))
                .state(state.clone())
                .program(|cx| async move {
                    cx.add(kv::Namespace::new("Cache"));
                    Ok(())
                })
        };
        let mut options = Options::stage("prod");
        app().deploy(&options).await.unwrap();
        let (title, occupant) = {
            let mut account = account.lock().unwrap();
            let (id, kv) = account.kv.pop_first().unwrap();
            account.kv.insert(format!("{id}-again"), kv.clone());
            (kv.title, format!("{id}-again"))
        };
        let writes = account.lock().unwrap().writes.len();

        let report = app().drift(&options).await.unwrap();
        assert_eq!(report.resources["Cache"], spelter::Drift::Replaced);
        options.force = true;
        let error = app().plan(&options).await.unwrap_err().to_string();
        assert!(
            error.contains("Cache: its recorded object is gone and another is in its place: it already exists and has no ownership record in this state; "),
            "{error}"
        );
        options.force = false;
        let done = app().destroy(&options).await.unwrap();
        assert_eq!(done.changes, [("Cache".to_owned(), Action::Forget)]);
        assert!(state.list("stores", "prod").await.unwrap().is_empty());
        let account = account.lock().unwrap();
        assert!(
            account.writes[writes..].is_empty(),
            "{:?}",
            &account.writes[writes..]
        );
        assert_eq!(account.kv[&occupant].title, title);
    }

    #[tokio::test]
    async fn a_bucket_or_index_made_again_by_someone_else_is_neither_changed_nor_deleted() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        app(&server, &state, r2::StorageClass::Standard)
            .deploy(&options)
            .await
            .unwrap();
        let (buckets, indexes) = {
            let mut account = account.lock().unwrap();
            let buckets: Vec<String> = account.buckets.keys().cloned().collect();
            let indexes: Vec<String> = account.indexes.keys().cloned().collect();
            for name in &buckets {
                let created = account.now();
                let bucket = account.buckets.get_mut(name).unwrap();
                bucket.created = created;
                bucket.objects = 1;
            }
            for name in &indexes {
                let created = account.now();
                account.indexes.get_mut(name).unwrap().created = created;
            }
            (buckets, indexes)
        };
        assert_eq!(buckets.len(), 2);
        assert_eq!(indexes.len(), 2);
        let writes = account.lock().unwrap().writes.len();

        let error = app(&server, &state, r2::StorageClass::InfrequentAccess)
            .deploy(&options)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Files and Logs: its recorded object is gone and another is in its place: it already exists and has no ownership record in this state; "),
            "{error}"
        );

        let done = app(&server, &state, r2::StorageClass::Standard)
            .destroy(&options)
            .await
            .unwrap();
        assert!(
            done.changes
                .iter()
                .all(|(_, action)| *action == Action::Forget),
            "{:?}",
            done.changes
        );
        assert!(state.list("stores", "prod").await.unwrap().is_empty());
        let account = account.lock().unwrap();
        assert!(
            account.writes[writes..].is_empty(),
            "{:?}",
            &account.writes[writes..]
        );
        assert_eq!(account.buckets.len(), 2);
        assert_eq!(account.indexes.len(), 2);
    }

    #[tokio::test]
    async fn a_bucket_on_a_later_page_of_the_list_is_found() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let app = || {
            Stack::new("stores")
                .provide(Cloudflare::mock(server.uri()).account(simulator::ACCOUNT))
                .state(state.clone())
                .program(|cx| async move {
                    cx.add(r2::Bucket::new("Files").name("files"));
                    Ok(())
                })
        };
        app().deploy(&options).await.unwrap();
        {
            let mut account = account.lock().unwrap();
            for n in 0..1000 {
                let created = account.now();
                account.buckets.insert(
                    format!("a-files-{n:04}"),
                    simulator::Bucket {
                        storage_class: "Standard".into(),
                        location: None,
                        objects: 0,
                        created,
                    },
                );
            }
        }
        assert!(app().plan(&options).await.unwrap().is_noop());
        app().destroy(&options).await.unwrap();
        let account = account.lock().unwrap();
        assert!(!account.buckets.contains_key("files"));
        assert_eq!(account.buckets.len(), 1000);
    }
}

mod secrets {
    use super::*;
    use std::sync::Mutex;

    static ROTATED: Mutex<String> = Mutex::new(String::new());
    static SAVED: Mutex<String> = Mutex::new(String::new());

    pub struct Rotated;
    impl spelter::SecretSource for Rotated {
        const NAME: &'static str = "SPELTER_DEPLOY_ROTATED";
        fn read() -> spelter::Result<spelter::Secret<String>> {
            Ok(spelter::Secret::new(ROTATED.lock().unwrap().clone()))
        }
    }

    pub struct Saved;
    impl spelter::SecretSource for Saved {
        const NAME: &'static str = "SPELTER_DEPLOY_SAVED";
        fn read() -> spelter::Result<spelter::Secret<String>> {
            Ok(spelter::Secret::new(SAVED.lock().unwrap().clone()))
        }
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct WithRotated {
        token: spelter::SecretValue<Rotated>,
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct WithSaved {
        token: spelter::SecretValue<Saved>,
    }

    async fn rotated(_: &WithRotated, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn saved(_: &WithSaved, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn without(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    fn module_for(contract: &spelter::BindingContract) -> (tempfile::TempDir, Artifact) {
        let dir = module();
        fs::write(
            dir.path().join("index_bg.wasm"),
            crate::build::evidence(contract),
        )
        .unwrap();
        let artifact = Artifact::from_path(dir.path()).unwrap();
        (dir, artifact)
    }

    fn all_files(path: &std::path::Path) -> String {
        let mut all = String::new();
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                all.push_str(&all_files(&path));
            } else {
                all.push_str(&String::from_utf8_lossy(&fs::read(&path).unwrap()));
            }
        }
        all
    }

    fn uploaded(account: &simulator::Account, name: &str) -> Option<String> {
        let (_, script) = account.scripts.iter().next().unwrap();
        script.secrets.get(name).cloned()
    }

    #[tokio::test]
    async fn a_new_value_is_uploaded_and_a_secret_no_longer_declared_goes() {
        let (server, account) = simulator::account().await;
        let statedir = tempfile::tempdir().unwrap();
        let state = spelter::LocalState::new(statedir.path().join("state"));
        let (_with, with) = module_for(&<WithRotated as spelter::Bindings<Worker>>::CONTRACT);
        let (_without, plain) = module_for(&<() as spelter::Bindings<Worker>>::CONTRACT);
        let options = Options::stage("prod");
        let step = |secret: bool| {
            let app = stack_with_key()
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(state.clone())
                .program(move |cx| async move {
                    if secret {
                        cx.add(Worker::new("Api").handler(rotated));
                    } else {
                        cx.add(Worker::new("Api").handler(without));
                    }
                    Ok(())
                });
            let module = if secret { with.clone() } else { plain.clone() };
            let options = options.clone();
            async move {
                crate::build::PREBUILT
                    .scope(module, async {
                        let plan = app.plan(&options).await.unwrap();
                        app.deploy(&options).await.unwrap();
                        plan
                    })
                    .await
            }
        };
        let canary_free = |plan: &spelter::Plan| {
            assert!(!plan.to_string().contains("canary"), "{plan}");
            assert!(
                !all_files(statedir.path()).contains("canary"),
                "state holds it"
            );
            let account = account.lock().unwrap();
            let (_, script) = account.scripts.iter().next().unwrap();
            assert!(!script.metadata.to_string().contains("canary"));
        };

        *ROTATED.lock().unwrap() = "canary-one-7d1e".into();
        let plan = step(true).await;
        canary_free(&plan);
        assert_eq!(
            uploaded(&account.lock().unwrap(), "ROTATED").as_deref(),
            Some("canary-one-7d1e")
        );

        let uploads = || {
            account
                .lock()
                .unwrap()
                .writes
                .iter()
                .filter(|w| {
                    w.starts_with("PUT")
                        && w.contains("/workers/scripts/")
                        && !w.contains("/schedules")
                })
                .count()
        };
        let before = uploads();
        let plan = step(true).await;
        assert!(plan.is_noop(), "{plan}");
        assert_eq!(uploads(), before, "an unchanged Worker was uploaded");

        *ROTATED.lock().unwrap() = "canary-two-91aa".into();
        let plan = step(true).await;
        assert!(!plan.is_noop(), "{plan}");
        canary_free(&plan);
        assert_eq!(
            uploaded(&account.lock().unwrap(), "ROTATED").as_deref(),
            Some("canary-two-91aa"),
            "the new value was not uploaded"
        );

        step(false).await;
        let account = account.lock().unwrap();
        let (_, script) = account.scripts.iter().next().unwrap();
        assert!(script.secrets.is_empty(), "{:?}", script.secrets.keys());
        assert!(
            !script.metadata["bindings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["name"] == "ROTATED")
        );
    }

    struct Held;

    impl spelter::Bindings<Worker> for Held {
        const CONTRACT: spelter::BindingContract = spelter::BindingContract::Label("secret");
        type Wiring = String;

        fn grant(_: &spelter::Scope) -> spelter::Result<spelter::Grant<Worker, String>> {
            Ok(spelter::Grant::new("Test.Held", "HELD".to_owned()).allow(
                crate::binding::Allow::binding(
                    "HELD",
                    crate::values::SECRET_TEXT,
                    [(
                        "text",
                        spelter::Input::from(spelter::Secret::new("held-canary".to_owned()))
                            .erase(),
                    )],
                ),
            ))
        }

        async fn connect(_: String, _: &crate::worker::Env) -> spelter::Result<Self> {
            Ok(Held)
        }
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct WithHeld {
        held: Held,
    }

    async fn held(_: &WithHeld, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn a_held_secret_in_a_binding_cannot_be_saved_as_a_plan() {
        let (server, _account) = simulator::account().await;
        let (_with, with) = module_for(&<WithHeld as spelter::Bindings<Worker>>::CONTRACT);
        let app = stack_with_key()
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(MemoryState::new())
            .program(|cx| async move {
                cx.add(Worker::new("Api").handler(held));
                Ok(())
            });
        let Err(error) = crate::build::PREBUILT
            .scope(with, app.save_plan(&Options::stage("prod")))
            .await
        else {
            panic!("saved a plan whose permission holds a secret nothing reads again")
        };
        assert!(
            error.to_string().contains("a held secret is not portable"),
            "{error}"
        );
        assert!(!error.to_string().contains("canary"));
    }

    #[derive(Default, Clone)]
    pub struct Generator;

    #[spelter::attrs]
    pub struct Generated {
        password: spelter::Secret,
    }

    #[spelter::resource("Test.Password", attrs=Generated, provider=Generator)]
    pub struct Password {
        label: String,
    }

    spelter::manages!(Generator: Password);

    impl spelter::Provider<Password> for Generator {
        fn observation(&self) -> spelter::Observation {
            spelter::Observation::StateOnly
        }

        fn physical_key(
            &self,
            identity: spelter::Identity<'_>,
            _: &PasswordProps,
        ) -> spelter::Result<String> {
            Ok(identity.id.to_owned())
        }

        async fn observe(
            &self,
            _: spelter::Observe<'_, Password>,
        ) -> spelter::Result<Option<spelter::Found<PublicGenerated>>> {
            Ok(None)
        }

        async fn apply(&self, request: spelter::Apply<'_, Password>) -> spelter::Result<Generated> {
            Ok(Generated {
                password: spelter::Secret::new(format!("{}-canary-5e1d", request.props.label)),
            })
        }

        async fn delete(&self, _: spelter::Delete<'_, Password>) -> spelter::Result<()> {
            Ok(())
        }
    }

    spelter::declare! {
        pub Vault: Password = Password::new("Vault").label("vault");
    }

    struct FromVault;

    impl spelter::Bindings<Worker> for FromVault {
        const CONTRACT: spelter::BindingContract = spelter::BindingContract::Label("secret");
        type Wiring = String;

        fn grant(cx: &spelter::Scope) -> spelter::Result<spelter::Grant<Worker, String>> {
            let vault = cx.resolve::<Vault>();
            Ok(
                spelter::Grant::new("Test.FromVault", "VAULT".to_owned()).allow(
                    crate::binding::Allow::binding(
                        "VAULT",
                        crate::values::SECRET_TEXT,
                        [("text", spelter::Input::from(&vault.password).erase())],
                    ),
                ),
            )
        }

        async fn connect(_: String, _: &crate::worker::Env) -> spelter::Result<Self> {
            Ok(FromVault)
        }
    }

    #[derive(spelter::Bindings)]
    #[allow(dead_code)]
    struct WithVault {
        vault: FromVault,
    }

    async fn vaulted(_: &WithVault, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn a_private_attribute_in_a_binding_cannot_be_saved_as_a_plan() {
        let (server, _account) = simulator::account().await;
        let (_with, with) = module_for(&<WithVault as spelter::Bindings<Worker>>::CONTRACT);
        let state = MemoryState::new();
        let stack = || {
            stack_with_key()
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(state.clone())
        };
        let options = Options::stage("prod");
        stack()
            .program(|cx| async move {
                cx.add(Vault);
                Ok(())
            })
            .deploy(&options)
            .await
            .unwrap();
        let app = stack().program(|cx| async move {
            cx.add(Vault);
            cx.add(Worker::new("Api").handler(vaulted));
            Ok(())
        });
        let Err(error) = crate::build::PREBUILT
            .scope(with, app.save_plan(&options))
            .await
        else {
            panic!("saved a plan whose permission holds a private attribute")
        };
        assert!(
            error.to_string().contains(
                "Api has private permission statements in vault. Only public permissions and named secrets can be approved"
            ),
            "{error}"
        );
        assert!(!error.to_string().contains("canary"));
    }

    #[tokio::test]
    async fn a_worker_given_a_secret_is_saved_as_a_plan_that_names_it() {
        let (server, account) = simulator::account().await;
        let (_with, with) = module_for(&<WithSaved as spelter::Bindings<Worker>>::CONTRACT);
        let app = stack_with_key()
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .provide_secret::<Saved>()
            .state(MemoryState::new())
            .program(|cx| async move {
                cx.add(Worker::new("Api").handler(saved));
                Ok(())
            });
        let options = Options::stage("prod");
        *SAVED.lock().unwrap() = "canary-saved-31c0".into();
        let review = crate::build::PREBUILT
            .scope(with.clone(), app.save_plan(&options))
            .await
            .unwrap()
            .1;
        let text = serde_json::to_string(&review).unwrap();
        assert!(!text.contains("canary"), "the saved plan holds the value");
        let access = &review.permissions().unwrap().resources["Api"].access;
        assert_eq!(
            access.bindings["token"][0]["text"],
            "<secret SPELTER_DEPLOY_SAVED>"
        );
        assert!(
            access
                .secrets
                .iter()
                .any(|s| s.name == "SPELTER_DEPLOY_SAVED"
                    && s.pointer == "/given/token/allow/0/text"),
            "{:?}",
            access.secrets
        );

        *SAVED.lock().unwrap() = "canary-changed-77e2".into();
        let refused = crate::build::PREBUILT
            .scope(
                with.clone(),
                app.apply_saved(&review, review.digest(), false),
            )
            .await;
        let Err(error) = refused else {
            panic!("applied a reviewed plan with a different secret")
        };
        assert!(!error.to_string().contains("canary"), "{error}");
        assert!(account.lock().unwrap().scripts.is_empty());

        *SAVED.lock().unwrap() = "canary-saved-31c0".into();
        let (_, receipt) = crate::build::PREBUILT
            .scope(with, app.apply_saved(&review, review.digest(), false))
            .await
            .unwrap();
        assert!(!serde_json::to_string(&receipt).unwrap().contains("canary"));
        assert_eq!(
            uploaded(&account.lock().unwrap(), "SAVED").as_deref(),
            Some("canary-saved-31c0")
        );
    }
}

#[tokio::test]
async fn a_plan_shares_kv_lists_and_a_deploy_reads_them_again_to_write() {
    use crate::kv::Namespace;
    let (server, account) = simulator::account().await;
    {
        let mut acct = account.lock().unwrap();
        for i in 0..120 {
            acct.kv.insert(
                format!("pre-{i:03}"),
                simulator::Kv {
                    title: format!("pre-title-{i:03}"),
                    jurisdiction: None,
                },
            );
        }
    }
    let state = MemoryState::new();
    let app = Stack::new("kvpass")
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(state)
        .program(|cx| async move {
            for i in 0..10 {
                cx.add(Namespace::new(format!("k{i}")));
            }
            Ok(())
        });
    let opts = Options::stage("prod");
    let before = server.received_requests().await.unwrap().len();
    app.plan(&opts).await.unwrap();
    let first_plan = server.received_requests().await.unwrap().len() - before;
    assert_eq!(first_plan, 2);

    let before = server.received_requests().await.unwrap().len();
    app.plan(&opts).await.unwrap();
    let second_plan = server.received_requests().await.unwrap().len() - before;
    assert_eq!(second_plan, 2);

    let before = server.received_requests().await.unwrap().len();
    app.deploy(&opts).await.unwrap();
    let deploy = server.received_requests().await.unwrap().len() - before;
    assert_eq!(deploy, 52);
}

#[tokio::test]
async fn a_bucket_exchanged_after_approval_is_neither_deleted_nor_adopted() {
    use crate::r2::{Bucket, StorageClass};
    use spelter::futures::future::BoxFuture;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    use wiremock::{Mock, MockServer, Request, matchers::any};

    struct Arm(Arc<AtomicUsize>);
    impl spelter::Approver for Arm {
        fn plan<'a>(&'a self, _: &'a spelter::Plan) -> BoxFuture<'a, bool> {
            self.0.store(1, SeqCst);
            Box::pin(async { true })
        }
        fn amendment<'a>(&'a self, _: spelter::Amendment<'a>) -> BoxFuture<'a, bool> {
            panic!()
        }
    }

    for adopt in [false, true] {
        let server = MockServer::start().await;
        let account = Arc::new(Mutex::new(simulator::Account::default()));
        let arm = Arm(Arc::default());
        let count = arm.0.clone();
        let cloud = account.clone();
        Mock::given(any())
            .respond_with(move |req: &Request| {
                let mut state = cloud.lock().unwrap();
                let response = state.respond(req);
                if req.method.as_str() == "GET"
                    && req.url.path().ends_with("/r2/buckets")
                    && count.load(SeqCst) != 0
                    && count.fetch_add(1, SeqCst) == 1
                {
                    let newer = state.now();
                    state.buckets.get_mut("files").unwrap().created = newer;
                }
                response
            })
            .mount(&server)
            .await;
        let app = |state: MemoryState, class| {
            Stack::new("stores")
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(state)
                .program(move |cx| async move {
                    cx.add(Bucket::new("Files").name("files").storage_class(class));
                    Ok(())
                })
        };
        let mut opts = Options::stage("prod");
        let initial = app(MemoryState::new(), StorageClass::Standard);
        initial.deploy(&opts).await.unwrap();
        let result = if adopt {
            opts.adopt = true;
            app(MemoryState::new(), StorageClass::InfrequentAccess)
                .deploy_with(&opts, &spelter::Silent, &arm)
                .await
                .map(drop)
        } else {
            initial
                .destroy_with(&opts, &spelter::Silent, &arm)
                .await
                .map(drop)
        };
        let state = account.lock().unwrap();
        println!(
            "adopt={adopt} result={result:?} writes={:?} after={:?}",
            state.writes, state.buckets
        );
        assert_eq!(state.writes, ["POST r2/buckets"], "adopt={adopt}");
        assert_eq!(state.buckets["files"].storage_class, "Standard");
    }
}

mod durable_objects {
    use super::*;
    use crate::durable::{Object, Objects, On, State, object};
    use std::future::Future;

    pub struct Room;
    pub struct Hall;
    pub struct Lobby;

    impl Object for Lobby {
        const CLASS: &'static str = "Lobby";
        type Given = ChatDeps;
        async fn start(_: State, _: &ChatDeps) -> spelter::Result<Self> {
            Ok(Lobby)
        }
        async fn fetch(&self, _: &ChatDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok("lobby"))
        }
    }

    impl Object for Room {
        const CLASS: &'static str = "Room";
        type Given = ChatDeps;
        async fn start(_: State, _: &ChatDeps) -> spelter::Result<Self> {
            Ok(Room)
        }
        async fn fetch(&self, _: &ChatDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok("room"))
        }
    }

    impl Object for Hall {
        const CLASS: &'static str = "Hall";
        type Given = HallDeps;
        async fn start(_: State, _: &HallDeps) -> spelter::Result<Self> {
            Ok(Hall)
        }
        async fn fetch(&self, _: &HallDeps, _: Request) -> spelter::Result<Response> {
            Ok(Response::ok("hall"))
        }
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ChatDeps {
        rooms: Objects<Room>,
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct HallDeps {
        halls: Objects<Hall>,
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct FrontDeps {
        rooms: Objects<Room, On<Chat>>,
    }

    async fn chat(_: &ChatDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn hall(_: &HallDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn front(_: &FrontDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    spelter::declare! {
        pub Chat: Worker<ChatDeps> = Worker::new("Chat").handler(chat).hosts::<Room>();
        pub Hub: Worker<ChatDeps> = Worker::new("Hub").handler(chat).hosts::<Room>().destroy();
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct LobbyDeps {
        rooms: Objects<Room, On<Hub>>,
    }

    pub struct Desk;

    #[object]
    impl Object for Desk {
        const CLASS: &'static str = "Desk";
        type Given = ();

        async fn start(_: State, _: &()) -> spelter::Result<Self> {
            Ok(Desk)
        }

        #[call]
        async fn ring(&self, _: &()) -> spelter::Result<u64> {
            Ok(1)
        }
    }

    spelter::declare! {
        pub Reception: Worker<()> = Worker::new("Reception").handler(super::serve).hosts::<Desk>();
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct CallerDeps {
        desks: Objects<Desk, On<Reception>>,
    }

    async fn caller(_: &CallerDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    pub struct Booth;

    #[object]
    impl Object for Booth {
        const CLASS: &'static str = "Booth";
        type Given = BoothDeps;

        async fn start(_: State, _: &BoothDeps) -> spelter::Result<Self> {
            Ok(Booth)
        }

        #[call]
        async fn book(&self, _: &BoothDeps) -> spelter::Result<u64> {
            Ok(1)
        }
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct BoothDeps {
        booths: Objects<Booth>,
    }

    async fn booths(_: &BoothDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn lobby(_: &LobbyDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        program: impl Fn(Scope) + Send + Sync + 'static,
    ) -> spelter::App {
        let program = std::sync::Arc::new(program);
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                program(cx);
                async { Ok(()) }
            })
    }

    async fn built<T>(future: impl Future<Output = T>) -> T {
        use spelter::Bindings;
        let contracts = [
            &<ChatDeps as Bindings<Worker>>::CONTRACT,
            &<HallDeps as Bindings<Worker>>::CONTRACT,
            &<FrontDeps as Bindings<Worker>>::CONTRACT,
            &<LobbyDeps as Bindings<Worker>>::CONTRACT,
            &<CallerDeps as Bindings<Worker>>::CONTRACT,
            &<BoothDeps as Bindings<Worker>>::CONTRACT,
        ];
        simulator::with_module(&contracts, future).await
    }

    fn uploaded(account: &std::sync::Mutex<simulator::Account>, prefix: &str) -> serde_json::Value {
        let account = account.lock().unwrap();
        let (_, script) = (account.scripts.iter())
            .find(|(name, _)| name.starts_with(prefix))
            .unwrap();
        script.metadata.clone()
    }

    fn namespaces(account: &std::sync::Mutex<simulator::Account>) -> Vec<(String, bool)> {
        let account = account.lock().unwrap();
        let namespaces = account.namespaces.values();
        namespaces
            .map(|n| (n.class.clone(), n.use_sqlite))
            .collect()
    }

    #[tokio::test]
    async fn a_class_is_hosted_by_its_worker_and_bound_from_another() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let program = || {
            app(&server, &state, |cx| {
                cx.add(Worker::new("Front").handler(front));
                cx.add(Worker::new("Plain").handler(super::serve));
            })
        };
        let options = Options::stage("prod");
        let plan = built(program().plan(&options)).await.unwrap();
        assert!(
            plan.to_string()
                .contains("\n    makes the Durable Object class Room, stored in SQLite\n"),
            "{plan}"
        );
        built(program().deploy(&options)).await.unwrap();

        let chat = uploaded(&account, "web-chat-prod-");
        assert_eq!(chat["main_module"], "spelter.mjs");
        assert_eq!(
            chat["exports"],
            serde_json::json!({"Room": {"type": "durable-object", "storage": "sqlite"}})
        );
        let own = (chat["bindings"].as_array().unwrap().iter())
            .find(|binding| binding["name"] == "ROOM")
            .unwrap();
        assert_eq!(
            own,
            &serde_json::json!({"name": "ROOM", "type": "durable_object_namespace", "class_name": "Room"})
        );
        let script = {
            let account = account.lock().unwrap();
            let mut names = account.scripts.keys();
            names
                .find(|name| name.starts_with("web-chat-prod-"))
                .unwrap()
                .clone()
        };
        let front = uploaded(&account, "web-front-prod-");
        assert!(front.get("exports").is_none() && front["main_module"] == "index.js");
        let bound = (front["bindings"].as_array().unwrap().iter())
            .find(|binding| binding["name"] == "CHAT_ROOM")
            .unwrap();
        assert_eq!(
            bound,
            &serde_json::json!({"name": "CHAT_ROOM", "type": "durable_object_namespace", "class_name": "Room", "script_name": script})
        );
        let build = |metadata: &serde_json::Value| {
            let bindings = metadata["bindings"].as_array().unwrap().iter();
            let mut builds = bindings.filter(|binding| binding["name"] == "SPELTER_BUILD");
            builds.next().map(|binding| binding["text"].clone())
        };
        assert!(build(&chat).is_some_and(|build| build.as_str().is_some_and(|b| b.len() == 64)));
        assert_eq!(build(&front), build(&chat));
        assert_eq!(build(&uploaded(&account, "web-plain-prod-")), None);
        assert_eq!(namespaces(&account), [("Room".to_owned(), true)]);
        let modules = account.lock().unwrap().scripts[&script].modules.clone();
        assert!(modules.contains(&"spelter.mjs".to_owned()), "{modules:?}");
        assert!(built(program().plan(&options)).await.unwrap().is_noop());
    }

    mod with_a_job {
        use super::*;

        pub struct Errands(State);

        #[object]
        impl Object for Errands {
            const CLASS: &'static str = "Errands";
            type Given = ();

            async fn start(state: State, _: &()) -> spelter::Result<Self> {
                Ok(Errands(state))
            }

            #[call]
            pub async fn look(&self, _: &()) -> spelter::Result<u64> {
                Ok(self.0.sql().size())
            }

            #[job]
            async fn give_up(&self, _: &(), seat: u32) -> spelter::Result<()> {
                self.0.kv().put("seat", &seat)
            }
        }
    }

    mod with_another_form {
        use super::*;

        pub struct Errands(State);

        #[object]
        impl Object for Errands {
            const CLASS: &'static str = "Errands";
            type Given = ();

            async fn start(state: State, _: &()) -> spelter::Result<Self> {
                Ok(Errands(state))
            }

            #[call]
            pub async fn look(&self, _: &()) -> spelter::Result<u64> {
                Ok(self.0.sql().size())
            }

            #[job]
            async fn give_up(&self, _: &(), seat: u32, why: String) -> spelter::Result<()> {
                self.0.kv().put("seat", &(seat, why))
            }
        }
    }

    mod without_jobs {
        use super::*;

        pub struct Errands(State);

        #[object]
        impl Object for Errands {
            const CLASS: &'static str = "Errands";
            type Given = ();

            async fn start(state: State, _: &()) -> spelter::Result<Self> {
                Ok(Errands(state))
            }

            #[call]
            pub async fn look(&self, _: &()) -> spelter::Result<u64> {
                Ok(self.0.sql().size())
            }
        }
    }

    #[tokio::test]
    async fn the_plan_names_the_jobs_a_program_has_no_longer() {
        let options = Options::stage("prod");
        let (server, _account) = simulator::account().await;
        let state = MemoryState::new();
        fn errands<C: Object<Given = ()>>(cx: Scope) {
            let errands = Worker::new("Errands").handler(super::serve);
            cx.add(errands.hosts::<C>().destroy());
        }
        let plan = async |program: Program| {
            let app = app(&server, &state, program);
            built(app.plan(&options)).await.unwrap().to_string()
        };
        let deploy = async |program: Program| {
            let app = app(&server, &state, program);
            built(app.deploy(&options)).await.unwrap();
        };
        let lost = "the job give_up of the Durable Object class Errands ";
        deploy(errands::<with_a_job::Errands>).await;
        let same = plan(errands::<with_a_job::Errands>).await;
        assert!(!same.contains(lost), "{same}");
        let gone = plan(errands::<without_jobs::Errands>).await;
        let says = "is gone, `give_up(seat: u32)`: those stored fail and are kept until it is back, or they are cancelled";
        assert!(gone.contains(&format!("{lost}{says}")), "{gone}");
        let other = plan(errands::<with_another_form::Errands>).await;
        let says = "is now `give_up(seat: u32, why: String)` and was `give_up(seat: u32)`: those stored fail and are kept until it is as it was, or they are cancelled";
        assert!(other.contains(&format!("{lost}{says}")), "{other}");
        deploy(errands::<without_jobs::Errands>).await;
        let back = plan(errands::<with_a_job::Errands>).await;
        assert!(!back.contains(lost), "{back}");
    }

    /// One class, or that class renamed, with the schema of a version.
    pub struct Seats<const SCHEMA: char, const RENAMED: bool>;

    impl<const S: char, const RENAMED: bool> Object for Seats<S, RENAMED> {
        const CLASS: &'static str = if RENAMED { "Stalls" } else { "Seats" };
        const SCHEMA: &'static [&'static str] = match S {
            'a' => &["CREATE TABLE seats (id)"],
            'b' => &["CREATE TABLE seats (id)", "ALTER TABLE seats\nADD who"],
            'w' => &["CREATE TABLE seats (id)", "ALTER TABLE seats\r\nADD who"],
            'c' => &["CREATE TABLE seats (id, who)", "ALTER TABLE seats ADD paid"],
            'd' => &["CREATE TABLE seats (id)", "ALTER TABLE seats ADD paid"],
            'e' => &[
                "CREATE TABLE seats (id)",
                "ALTER TABLE seats\nADD who",
                "SELECT 1",
            ],
            'f' => &[
                "CREATE TABLE seats (id)",
                "ALTER TABLE seats\nADD who",
                "SELECT 2",
            ],
            _ => &[],
        };
        type Given = ();
        async fn start(_: State, _: &()) -> spelter::Result<Self> {
            Ok(Seats)
        }
        async fn fetch(&self, _: &(), _: Request) -> spelter::Result<Response> {
            Ok(Response::ok("seats"))
        }
    }

    type Program = fn(Scope);

    fn theatre<const S: char>(cx: Scope) {
        let theatre = Worker::new("Theatre").handler(super::serve);
        cx.add(theatre.hosts::<Seats<S, false>>().destroy());
    }

    fn stalls<const S: char>(cx: Scope) {
        let theatre = Worker::new("Theatre").handler(super::serve);
        let theatre = theatre.hosts::<Seats<S, true>>();
        cx.add(theatre.class_renamed_from("Seats"));
    }

    #[tokio::test]
    async fn an_edited_step_of_a_schema_is_refused_in_the_plan() {
        let options = Options::stage("prod");
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let plan = async |program: Program| {
            let app = app(&server, &state, program);
            built(app.plan(&options)).await.map(|plan| plan.to_string())
        };
        let deploy = async |program: Program| {
            built(app(&server, &state, program).deploy(&options))
                .await
                .map(drop)
        };
        deploy(theatre::<'a'>).await.unwrap();
        deploy(theatre::<'b'>).await.unwrap();
        let writes = account.lock().unwrap().writes.len();
        let edited = r#"the Durable Object class Seats: step 1 of the schema, "CREATE TABLE seats (id)", was changed after its objects ran it. Put it back as it was, and add another step for the change"#;
        for refused in [
            plan(theatre::<'c'>).await.map(drop),
            deploy(theatre::<'c'>).await,
        ] {
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains(edited), "{refused}");
        }
        assert_eq!(account.lock().unwrap().writes.len(), writes);
        plan(theatre::<'w'>).await.unwrap();

        let refused = plan(stalls::<'c'>).await.unwrap_err().to_string();
        assert!(
            refused.contains(&edited.replace("Seats:", "Stalls:")),
            "{refused}"
        );
        plan(stalls::<'b'>).await.unwrap();

        let fewer = plan(theatre::<'a'>).await.unwrap();
        let note = r#"the Durable Object class Seats no longer has step 2 of the schema, "ALTER TABLE seats"; objects that ran it keep what it did. Put it back before you add another"#;
        assert!(fewer.contains(note), "{fewer}");
        deploy(theatre::<'a'>).await.unwrap();
        let rolled_back = app(&server, &state, theatre::<'a'>);
        assert_eq!(
            built(rolled_back.drift(&options))
                .await
                .unwrap()
                .exit_code(),
            0
        );
        let gone =
            r#"step 2 of the schema, "ALTER TABLE seats", was changed after its objects ran it"#;
        for other in [theatre::<'d'>, stalls::<'d'>] {
            let refused = plan(other).await.unwrap_err().to_string();
            assert!(refused.contains(gone), "{refused}");
        }
        deploy(stalls::<'a'>).await.unwrap();
        let refused = plan(stalls::<'d'>).await.unwrap_err().to_string();
        assert!(refused.contains(gone), "{refused}");
        deploy(stalls::<'b'>).await.unwrap();

        deploy(|cx| {
            cx.add(Worker::new("Theatre").handler(super::serve).destroy());
        })
        .await
        .unwrap();
        deploy(theatre::<'c'>).await.unwrap();
    }

    #[tokio::test]
    async fn the_steps_of_an_upload_count_although_its_deploy_stopped() {
        let options = Options::stage("prod");
        let second = "Seats: step 2 of the schema, \"ALTER TABLE seats\", was changed after its objects ran it";
        for first in [false, true] {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let plan = async |program: Program| {
                let plan = built(app(&server, &state, program).plan(&options)).await;
                plan.map(|plan| plan.is_noop())
                    .map_err(|error| error.to_string())
            };
            let deploy = async |program: Program| {
                built(app(&server, &state, program).deploy(&options))
                    .await
                    .unwrap();
            };
            let stopped = async |at, program: Program| {
                account.lock().unwrap().refuses = Some(at);
                let stopped = built(app(&server, &state, program).deploy(&options)).await;
                let stopped = format!("{:#}", stopped.unwrap_err());
                assert!(stopped.contains("code 10021"), "{stopped}");
                account.lock().unwrap().refuses = None;
            };
            let (upload, afterwards) = (("PUT", ""), ("GET", "schedules"));
            if !first {
                deploy(theatre::<'a'>).await;
            }
            stopped(upload, theatre::<'b'>).await;
            assert_eq!(plan(theatre::<'d'>).await, Ok(false));

            stopped(afterwards, theatre::<'b'>).await;
            let refused = plan(theatre::<'d'>).await.unwrap_err();
            assert!(refused.contains(second), "{refused}");
            assert_eq!(plan(theatre::<'b'>).await, Ok(false));
            stopped(upload, theatre::<'e'>).await;
            assert_eq!(plan(theatre::<'f'>).await, Ok(false));
            let refused = plan(theatre::<'d'>).await.unwrap_err();
            assert!(refused.contains(second), "{refused}");

            deploy(theatre::<'b'>).await;
            assert_eq!(plan(theatre::<'b'>).await, Ok(true));
            let refused = plan(theatre::<'d'>).await.unwrap_err();
            assert!(refused.contains(second), "{refused}");
        }
    }

    #[tokio::test]
    async fn new_code_reaches_objects_in_use_when_the_program_says() {
        use crate::durable::Updates;
        use std::time::Duration;
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = |cpu: u32, updates: Option<Updates>| {
            app(&server, &state, move |cx| {
                let chat = Worker::new("Chat").handler(chat).hosts::<Room>();
                let chat = chat.cpu_ms(cpu);
                cx.add(match updates {
                    Some(updates) => chat.object_updates(updates),
                    None => chat,
                });
            })
        };
        let first = built(program(1, None).plan(&options)).await.unwrap();
        assert!(!first.to_string().contains("objects in use"), "{first}");
        built(program(1, None).deploy(&options)).await.unwrap();

        let soon = Some(Updates::Within(Duration::from_secs(60)));
        let split = Some(Updates::Within(Duration::from_millis(1500)));
        let now = Some(Updates::AtOnce);
        let up_to = |time: &str| {
            format!(
                "objects in use can go on with the old code for up to {time}, and then start again with the new"
            )
        };
        let alone =
            "a change of .object_updates() counts from the next upload, and alone uploads nothing";
        let null = serde_json::Value::Null;
        let minute = serde_json::json!({"mode": "deferred", "max_delay": 60});
        for (cpu, updates, note, sent) in [
            (2, None, up_to("5 minutes"), null.clone()),
            (2, soon, alone.to_owned(), null),
            (3, soon, up_to("1 minute"), minute.clone()),
            (3, now, alone.to_owned(), minute),
            (
                4,
                now,
                "objects in use start again with the new code within seconds; a request already running goes on with the old, and can no longer write".to_owned(),
                serde_json::json!({"mode": "immediate"}),
            ),
            (
                5,
                split,
                up_to("1.5 seconds"),
                serde_json::json!({"mode": "deferred", "max_delay": 1.5}),
            ),
        ] {
            let writes = account.lock().unwrap().writes.len();
            let plan = built(program(cpu, updates).plan(&options)).await.unwrap();
            assert!(plan.to_string().contains(&note), "{plan}");
            built(program(cpu, updates).deploy(&options)).await.unwrap();
            let wrote = account.lock().unwrap().writes.len() > writes;
            assert_eq!(wrote, note != alone, "{note}");
            assert_eq!(
                uploaded(&account, "web-chat-prod-")["code_update_strategy"],
                sent
            );
            let again = built(program(cpu, updates).plan(&options)).await.unwrap();
            assert!(again.is_noop(), "{again}");
        }

        let days = Some(Updates::Within(Duration::from_secs(172_800)));
        let refused = built(program(5, days).plan(&options)).await.unwrap_err();
        assert!(
            refused.to_string().contains("Cloudflare holds a code update of a Durable Object back for at most 24 hours, and .object_updates() asks for 48 hours"),
            "{refused}"
        );
        let alone = app(&server, &state, |cx| {
            let chat = Worker::new("Plain").handler(super::serve);
            cx.add(chat.object_updates(Updates::AtOnce));
        });
        let refused = built(alone.plan(&options)).await.unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("this Worker hosts no class: host one with .hosts(), or drop it"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn a_renamed_class_keeps_its_namespace() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        built(
            app(&server, &state, |cx| {
                cx.resolve::<Chat>();
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        let before = account.lock().unwrap().namespaces.clone();
        let renamed = || {
            app(&server, &state, |cx| {
                let chat = Worker::new("Chat").handler(hall).hosts::<Hall>();
                cx.add(chat.class_renamed_from("Room"));
            })
        };
        let plan = built(renamed().plan(&options)).await.unwrap();
        let text = plan.to_string();
        assert!(
            text.contains(
                "\n    renames the Durable Object class Room to Hall; its objects and their storage stay\n"
            ) && !text.contains("deletes"),
            "{plan}"
        );
        built(renamed().deploy(&options)).await.unwrap();
        assert_eq!(
            uploaded(&account, "web-chat-prod-")["exports"],
            serde_json::json!({
                "Hall": {"type": "durable-object", "storage": "sqlite"},
                "Room": {"type": "durable-object", "state": "renamed", "renamed_to": "Hall"}
            })
        );
        let after = account.lock().unwrap().namespaces.clone();
        assert_eq!(
            after.keys().collect::<Vec<_>>(),
            before.keys().collect::<Vec<_>>()
        );
        assert_eq!(namespaces(&account), [("Hall".to_owned(), true)]);
        assert!(built(renamed().plan(&options)).await.unwrap().is_noop());
    }

    #[tokio::test]
    async fn a_class_renamed_into_one_the_worker_has_is_refused_and_one_from_nothing_is_made() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let fresh = || {
            app(&server, &state, |cx| {
                let chat = Worker::new("Chat").handler(chat).hosts::<Room>();
                cx.add(chat.hosts::<Lobby>().class_renamed_from("Gone"));
            })
        };
        let plan = built(fresh().plan(&options)).await.unwrap();
        let made = "\n    makes the Durable Object class Lobby, stored in SQLite\n";
        assert!(plan.to_string().contains(made), "{plan}");
        built(fresh().deploy(&options)).await.unwrap();
        assert_eq!(
            uploaded(&account, "web-chat-prod-")["exports"],
            serde_json::json!({
                "Lobby": {"type": "durable-object", "storage": "sqlite"},
                "Room": {"type": "durable-object", "storage": "sqlite"}
            })
        );
        let before = account.lock().unwrap().writes.len();
        let occupied = app(&server, &state, |cx| {
            let chat = Worker::new("Chat").handler(chat).hosts::<Room>();
            cx.add(chat.class_renamed_from("Lobby").destroy());
        });
        let refused = built(occupied.plan(&options))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("the Durable Object class Room cannot take the objects of Lobby, since this Worker already has a class Room with objects of its own: rename Lobby to a class the Worker does not have, or drop .class_renamed_from(\"Lobby\") to delete Lobby"),
            "{refused}"
        );
        assert_eq!(account.lock().unwrap().writes.len(), before);
    }

    #[tokio::test]
    async fn a_class_or_its_worker_goes_with_its_storage_only_on_the_programs_word() {
        let storage = "the storage of every object of the Durable Object class Room";
        for whole in [false, true] {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let options = Options::stage("prod");
            let program = move |hosted: bool, destroy: bool| {
                app(&server, &state, move |cx| {
                    if hosted {
                        let worker = Worker::new("Chat").handler(chat).hosts::<Room>();
                        cx.add(if destroy { worker.destroy() } else { worker });
                    } else if !whole {
                        let worker = Worker::new("Chat").handler(super::serve);
                        cx.add(if destroy { worker.destroy() } else { worker });
                    }
                })
            };
            built(program(true, false).deploy(&options)).await.unwrap();
            let before = account.lock().unwrap().writes.len();
            let refused = built(program(false, false).deploy(&options))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains(storage) && refused.contains(".destroy()"),
                "{refused}"
            );
            assert_eq!(account.lock().unwrap().writes.len(), before);
            assert_eq!(namespaces(&account).len(), 1);
            if whole {
                built(program(true, true).deploy(&options)).await.unwrap();
            }
            let plan = built(program(false, true).plan(&options)).await.unwrap();
            let text = plan.to_string();
            let removed =
                "deletes the Durable Object class Room and the storage of all its objects";
            assert!(
                text.contains(&format!(
                    "also deletes what could not be looked into: {storage}"
                )) && (whole || text.contains(removed)),
                "{plan}"
            );
            built(program(false, true).deploy(&options)).await.unwrap();
            assert!(namespaces(&account).is_empty());
            let account = account.lock().unwrap();
            assert!(
                (account.reads.iter()).all(|read| !read.contains("durable_objects")),
                "{:?}",
                account.reads
            );
        }
    }

    #[tokio::test]
    async fn a_class_another_worker_still_binds_is_refused_in_words_that_say_what_to_do() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = move |binder: bool, room: bool| {
            app(&server, &state, move |cx| {
                if room {
                    cx.resolve::<Hub>();
                } else {
                    cx.add(Worker::new("Hub").handler(super::serve).destroy());
                }
                if binder {
                    cx.add(Worker::new("Front").handler(lobby));
                }
            })
        };
        built(program(true, true).deploy(&options)).await.unwrap();
        let ours = "Cloudflare keeps the Durable Object class Room, which the Worker Front of this stack and stage still binds. When this deploy drops that binding, deploy again once it has landed, which finishes the removal; when it deletes Front, keep hosting Room until a deploy has deleted Front, since a deploy that fails deletes nothing";
        for _ in 0..2 {
            let refused = built(program(false, false).deploy(&options)).await;
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains(ours), "{refused}");
        }
        built(program(false, true).deploy(&options)).await.unwrap();
        let outsider = simulator::Script {
            metadata: serde_json::json!({"bindings": [{
                "name": "ROOM", "type": "durable_object_namespace", "class_name": "Room",
                "script_name": uploaded_name(&account, "web-hub-prod-"),
            }]}),
            ..Default::default()
        };
        (account.lock().unwrap().scripts).insert("outsider".into(), outsider);
        let refused = built(program(false, false).deploy(&options)).await;
        let theirs = "Cloudflare keeps the Durable Object class Room, which the Worker outsider, outside this stack and stage, still binds: remove that binding, then deploy again";
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(theirs), "{refused}");
        account.lock().unwrap().scripts.remove("outsider");
        built(program(false, false).deploy(&options)).await.unwrap();
        assert!(namespaces(&account).is_empty());
    }

    fn uploaded_name(account: &std::sync::Mutex<simulator::Account>, prefix: &str) -> String {
        let account = account.lock().unwrap();
        let mut names = account.scripts.keys();
        names.find(|name| name.starts_with(prefix)).unwrap().clone()
    }

    #[tokio::test]
    async fn a_worker_that_calls_a_class_needs_a_date_with_rpc() {
        let (server, _account) = simulator::account().await;
        let options = Options::stage("prod");
        let program = |date: &'static str| {
            app(&server, &MemoryState::new(), move |cx| {
                cx.add(
                    Worker::new("Caller")
                        .handler(caller)
                        .compatibility_date(date),
                );
                cx.add(Worker::new("Front").handler(front).compatibility_date(date));
            })
        };
        let refused = built(program("2024-04-02").plan(&options))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("the binding RECEPTION_DESK makes calls to the Durable Object class Desk, which need a compatibility date of 2024-04-03 or later, and the Worker has 2024-04-02: write .compatibility_date(\"2024-04-03\") or a later date"),
            "{refused}"
        );
        built(program("2024-04-03").plan(&options)).await.unwrap();
        let own = |date: &'static str| {
            app(&server, &MemoryState::new(), move |cx| {
                let booths = Worker::new("Booths").handler(booths).hosts::<Booth>();
                cx.add(booths.compatibility_date(date));
            })
        };
        let refused = built(own("2024-04-02").plan(&options)).await.unwrap_err();
        assert!(
            refused.to_string().contains("the binding BOOTH makes calls to the Durable Object class Booth, which need a compatibility date of 2024-04-03 or later, and the Worker has 2024-04-02"),
            "{refused}"
        );
        built(own("2024-04-03").plan(&options)).await.unwrap();
        let fetching = app(&server, &MemoryState::new(), |cx| {
            cx.add(
                Worker::new("Front")
                    .handler(front)
                    .compatibility_date("2024-01-01"),
            );
        });
        built(fetching.plan(&options)).await.unwrap();
    }

    #[tokio::test]
    async fn a_worker_reaches_only_classes_that_are_hosted_where_it_says() {
        let (server, _account) = simulator::account().await;
        let options = Options::stage("prod");
        let refusals = [
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.add(Worker::new("Chat").handler(chat));
                }),
                "the binding ROOM reaches the Durable Object class Room, which this Worker does not host",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.add(Worker::new("Lobby").handler(chat).hosts::<Room>());
                    cx.add(Worker::new("Front").handler(front));
                    cx.add(Worker::new("Chat").handler(super::serve));
                }),
                "the binding CHAT_ROOM reaches the Durable Object class Room of the Worker Chat, which does not host it",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    let chat = Worker::new("Chat").handler(chat).hosts::<Room>();
                    cx.add(chat.class_renamed_from("Front/Room"));
                }),
                "moving a Durable Object class between Workers is not supported yet",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    let chat = Worker::new("Chat").handler(super::serve);
                    cx.add(chat.class_renamed_from("Room"));
                }),
                "class_renamed_from(\"Room\") follows the .hosts() of the class that was Room",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    let chat = Worker::new("Chat").handler(chat).hosts::<Room>();
                    let chat = chat.class_renamed_from("Old").hosts::<Lobby>();
                    cx.add(chat.class_renamed_from("Old"));
                }),
                "the Durable Object classes Room and Lobby are both renamed from Old, and only one can keep its objects: keep .class_renamed_from(\"Old\") on one of them",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    let chat = Worker::new("Chat").handler(chat).hosts::<Room>();
                    cx.add(chat.class_renamed_from("Old").class_renamed_from("Older"));
                }),
                "the Durable Object class Room is renamed from both Old and Older, and a class keeps the objects of one: keep one .class_renamed_from() after its .hosts()",
            ),
        ];
        for (app, says) in refusals {
            let refused = built(app.plan(&options)).await.unwrap_err().to_string();
            assert!(refused.contains(says), "{refused}");
        }
    }
}

mod entrypoints {
    use super::*;
    use crate::worker::{Calls, Entrypoint, On, entrypoint};
    use std::future::Future;
    use std::sync::Mutex;

    pub struct Accounts;

    #[entrypoint]
    impl Entrypoint for Accounts {
        const NAME: &'static str = "Accounts";
        type Given = ();

        #[call]
        async fn balance(_: &(), account: String) -> spelter::Result<u64> {
            Ok(account.len() as u64)
        }
    }

    pub struct Ledger;

    #[entrypoint]
    impl Entrypoint for Ledger {
        const NAME: &'static str = "Ledger";
        type Given = ();

        #[call]
        async fn total(_: &()) -> spelter::Result<u64> {
            Ok(0)
        }
    }

    pub struct Reserved;

    #[entrypoint]
    impl Entrypoint for Reserved {
        const NAME: &'static str = "entrypoint";
        type Given = ();

        #[call]
        async fn noop(_: &()) -> spelter::Result<()> {
            Ok(())
        }
    }

    spelter::declare! {
        pub Api: Worker<()> = Worker::new("Api").answers::<Accounts>();
        pub Bare: Worker<()> = Worker::new("Bare").handler(super::serve).answers::<Ledger>();
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct FrontDeps {
        accounts: Calls<Accounts, On<Api>>,
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct LostDeps {
        accounts: Calls<Accounts, On<Bare>>,
    }

    async fn front(_: &FrontDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn lost(_: &LostDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        program: impl Fn(Scope) + Send + Sync + 'static,
    ) -> spelter::App {
        let program = std::sync::Arc::new(program);
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                program(cx);
                async { Ok(()) }
            })
    }

    async fn built<T>(future: impl Future<Output = T>) -> T {
        use spelter::Bindings;
        let contracts = [
            &<FrontDeps as Bindings<Worker>>::CONTRACT,
            &<LostDeps as Bindings<Worker>>::CONTRACT,
        ];
        simulator::with_module(&contracts, future).await
    }

    fn script(account: &Mutex<simulator::Account>, prefix: &str) -> String {
        let account = account.lock().unwrap();
        let mut names = account.scripts.keys();
        names.find(|name| name.starts_with(prefix)).unwrap().clone()
    }

    fn metadata(account: &Mutex<simulator::Account>, script: &str) -> serde_json::Value {
        account.lock().unwrap().scripts[script].metadata.clone()
    }

    fn build(metadata: &serde_json::Value) -> Option<serde_json::Value> {
        let mut bindings = metadata["bindings"].as_array().unwrap().iter();
        let build = bindings.find(|binding| binding["name"] == "SPELTER_BUILD");
        build.map(|binding| binding["text"].clone())
    }

    #[tokio::test]
    async fn a_worker_that_only_answers_calls_exports_its_entrypoints_with_its_build() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = move |ledger: bool| {
            app(&server, &state, move |cx| {
                let api = Worker::new("Api").answers::<Accounts>();
                cx.add(if ledger { api.answers::<Ledger>() } else { api });
                cx.add(Worker::new("Plain").handler(super::serve));
            })
        };
        built(program(false).deploy(&options)).await.unwrap();
        let api = script(&account, "web-api-prod-");
        let uploaded = metadata(&account, &api);
        assert_eq!(uploaded["main_module"], "spelter.mjs");
        assert!(uploaded.get("exports").is_none(), "{uploaded}");
        let modules = account.lock().unwrap().scripts[&api].modules.clone();
        assert!(modules.contains(&"spelter.mjs".to_owned()), "{modules:?}");
        assert!(
            build(&uploaded).is_some_and(|build| build.as_str().is_some_and(|b| b.len() == 64))
        );
        let plain = metadata(&account, &script(&account, "web-plain-prod-"));
        assert_eq!(
            (plain["main_module"].clone(), build(&plain)),
            ("index.js".into(), None)
        );
        assert!(
            built(program(false).plan(&options))
                .await
                .unwrap()
                .is_noop()
        );

        let before = account.lock().unwrap().writes.len();
        built(program(true).deploy(&options)).await.unwrap();
        let writes = account.lock().unwrap().writes[before..].to_vec();
        assert!(
            writes.contains(&format!("PUT workers/scripts/{api}")),
            "{writes:?}"
        );
    }

    #[tokio::test]
    async fn a_binding_reaches_one_entrypoint_of_the_worker_that_answers_it() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = || {
            app(&server, &state, |cx| {
                cx.add(Worker::new("Front").handler(front));
            })
        };
        let plan = built(program().plan(&options)).await.unwrap().to_string();
        assert!(
            plan.contains("\n    + may call the entrypoint Accounts of Api\n"),
            "{plan}"
        );
        built(program().deploy(&options)).await.unwrap();
        let api = script(&account, "web-api-prod-");
        let front = metadata(&account, &script(&account, "web-front-prod-"));
        let mut bindings = front["bindings"].as_array().unwrap().iter();
        let bound = bindings.find(|binding| binding["name"] == "API_ACCOUNTS");
        assert_eq!(
            bound.unwrap(),
            &serde_json::json!({"name": "API_ACCOUNTS", "type": "service", "service": api, "entrypoint": "Accounts"})
        );
        assert_eq!(front["main_module"], "index.js");
        assert!(build(&front).is_some());
        assert_eq!(build(&front), build(&metadata(&account, &api)));
        assert!(built(program().plan(&options)).await.unwrap().is_noop());
    }

    #[tokio::test]
    async fn a_binding_to_an_entrypoint_its_worker_does_not_answer_is_refused() {
        let (server, _account) = simulator::account().await;
        let options = Options::stage("prod");
        let lost = app(&server, &MemoryState::new(), |cx| {
            cx.add(Worker::new("Lost").handler(lost));
        });
        let refused = built(lost.plan(&options)).await.unwrap_err().to_string();
        assert!(
            refused.contains("the binding BARE_ACCOUNTS reaches the Worker entrypoint Accounts of the Worker Bare, which does not answer it; answer it there with .answers(), or bind the Worker that does"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn an_entrypoint_needs_a_name_of_its_own_in_its_worker() {
        let (server, _account) = simulator::account().await;
        let options = Options::stage("prod");
        let refusals = [
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.add(
                        Worker::new("Api")
                            .answers::<Accounts>()
                            .answers::<Accounts>(),
                    );
                }),
                "the Worker answers two entrypoints named Accounts",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.add(Worker::new("Api").answers::<Reserved>());
                }),
                "the Worker entrypoint entrypoint needs another name, since JavaScript or the Worker's module already uses entrypoint",
            ),
        ];
        for (app, says) in refusals {
            let refused = built(app.plan(&options)).await.unwrap_err().to_string();
            assert!(refused.contains(says), "{refused}");
        }
    }
}

mod workflows {
    use super::*;
    use crate::durable::{self, Object};
    use crate::workflows::{Event, On, Step, Workflow, Workflows};
    use std::future::Future;
    use std::sync::Mutex;

    pub struct Checkout;
    pub struct Refund;
    pub struct Odd;
    pub struct Gate;
    pub struct Lengthy;
    pub struct Shout;

    impl Workflow for Checkout {
        const NAME: &'static str = "Checkout";
        type Given = ShopDeps;
        type Params = String;
        type Output = String;
        async fn run(_: &ShopDeps, event: Event<String>, _: &Step<Self>) -> Result<String> {
            Ok(event.params)
        }
    }

    impl Workflow for Refund {
        const NAME: &'static str = "Refund";
        type Given = ();
        type Params = String;
        type Output = String;
        async fn run(_: &(), event: Event<String>, _: &Step<Self>) -> Result<String> {
            Ok(event.params)
        }
    }

    impl Workflow for Odd {
        const NAME: &'static str = "Check-out";
        type Given = ();
        type Params = ();
        type Output = ();
        async fn run(_: &(), _: Event<()>, _: &Step<Self>) -> Result<()> {
            Ok(())
        }
    }

    impl Workflow for Gate {
        const NAME: &'static str = "Gate";
        type Given = ();
        type Params = ();
        type Output = ();
        async fn run(_: &(), _: Event<()>, _: &Step<Self>) -> Result<()> {
            Ok(())
        }
    }

    impl Workflow for Shout {
        const NAME: &'static str = "REFUND";
        type Given = ();
        type Params = String;
        type Output = String;
        async fn run(_: &(), event: Event<String>, _: &Step<Self>) -> Result<String> {
            Ok(event.params)
        }
    }

    impl Workflow for Lengthy {
        const NAME: &'static str = "AWorkflowWhoseNameRunsOnForFarTooLongForCloudflare";
        type Given = ();
        type Params = ();
        type Output = ();
        async fn run(_: &(), _: Event<()>, _: &Step<Self>) -> Result<()> {
            Ok(())
        }
    }

    pub struct Turnstile;

    impl Object for Turnstile {
        const CLASS: &'static str = "Gate";
        type Given = ();
        async fn start(_: durable::State, _: &()) -> Result<Self> {
            Ok(Turnstile)
        }
        async fn fetch(&self, _: &(), _: Request) -> Result<Response> {
            Ok(Response::ok("gate"))
        }
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ShopDeps {
        checkouts: Workflows<Checkout>,
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct FrontDeps {
        checkouts: Workflows<Checkout, On<Shop>>,
    }

    async fn shop(_: &ShopDeps, _: Request) -> Result<Response> {
        Ok(Response::ok(""))
    }

    async fn front(_: &FrontDeps, _: Request) -> Result<Response> {
        Ok(Response::ok(""))
    }

    spelter::declare! {
        pub Shop: Worker<ShopDeps> = Worker::new("Shop").handler(shop).runs::<Checkout>();
    }

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        program: impl Fn(Scope) + Send + Sync + 'static,
    ) -> spelter::App {
        let program = std::sync::Arc::new(program);
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                program(cx);
                async { Ok(()) }
            })
    }

    async fn built<T>(future: impl Future<Output = T>) -> T {
        use spelter::Bindings;
        let contracts = [
            &<ShopDeps as Bindings<Worker>>::CONTRACT,
            &<FrontDeps as Bindings<Worker>>::CONTRACT,
        ];
        simulator::with_module(&contracts, future).await
    }

    fn script(account: &Mutex<simulator::Account>, prefix: &str) -> String {
        let account = account.lock().unwrap();
        let mut names = account.scripts.keys();
        names.find(|name| name.starts_with(prefix)).unwrap().clone()
    }

    fn metadata(account: &Mutex<simulator::Account>, script: &str) -> serde_json::Value {
        account.lock().unwrap().scripts[script].metadata.clone()
    }

    fn bound(metadata: &serde_json::Value, name: &str) -> serde_json::Value {
        let mut bindings = metadata["bindings"].as_array().unwrap().iter();
        bindings.find(|b| b["name"] == name).unwrap().clone()
    }

    fn workflows(account: &Mutex<simulator::Account>) -> Vec<(String, String, String)> {
        let account = account.lock().unwrap();
        let workflows = account.workflows.iter();
        workflows
            .map(|(name, w)| (name.clone(), w.class_name.clone(), w.script_name.clone()))
            .collect()
    }

    fn writes(account: &Mutex<simulator::Account>) -> Vec<String> {
        account.lock().unwrap().writes.clone()
    }

    fn at(writes: &[String], write: &str) -> usize {
        let found = writes.iter().position(|w| w == write);
        found.unwrap_or_else(|| panic!("no {write} in {writes:?}"))
    }

    fn instances(account: &Mutex<simulator::Account>, workflow: &str, states: &[(&str, usize)]) {
        let mut account = account.lock().unwrap();
        let workflow = account.workflows.get_mut(workflow).unwrap();
        for (state, count) in states {
            for n in 0..*count {
                let id = format!("{state}-{n:03}");
                workflow.instances.insert(id, state.to_string());
            }
        }
    }

    #[tokio::test]
    async fn a_workflow_is_registered_after_its_worker_is_uploaded_and_bound_from_another() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let program = || {
            app(&server, &state, |cx| {
                cx.add(Worker::new("Front").handler(front));
            })
        };
        let options = Options::stage("prod");
        let plan = built(program().plan(&options)).await.unwrap();
        assert!(
            plan.to_string()
                .contains("\n    makes the workflow Checkout\n"),
            "{plan}"
        );
        built(program().deploy(&options)).await.unwrap();
        let shop = script(&account, "web-shop-prod-");
        let named = format!("{shop}-checkout");
        let metadata_of_shop = metadata(&account, &shop);
        assert_eq!(metadata_of_shop["main_module"], "spelter.mjs");
        assert!(metadata_of_shop.get("exports").is_none());
        assert_eq!(
            bound(&metadata_of_shop, "CHECKOUT"),
            serde_json::json!({"name": "CHECKOUT", "type": "workflow", "workflow_name": named, "class_name": "Checkout"})
        );
        let front = metadata(&account, &script(&account, "web-front-prod-"));
        assert_eq!(front["main_module"], "index.js");
        assert_eq!(
            bound(&front, "SHOP_CHECKOUT"),
            serde_json::json!({"name": "SHOP_CHECKOUT", "type": "workflow", "workflow_name": named, "class_name": "Checkout", "script_name": shop})
        );
        assert_eq!(
            workflows(&account),
            [(named.clone(), "Checkout".to_owned(), shop.clone())]
        );
        let writes = writes(&account);
        assert!(
            at(&writes, &format!("PUT workers/scripts/{shop}"))
                < at(&writes, &format!("PUT workflows/{named}")),
            "{writes:?}"
        );
        let modules = account.lock().unwrap().scripts[&shop].modules.clone();
        assert!(modules.contains(&"spelter.mjs".to_owned()), "{modules:?}");
        assert!(built(program().plan(&options)).await.unwrap().is_noop());
    }

    mod events {
        use super::*;
        use crate::queues::{Batch, Queue};
        use crate::workflows::{Change, Run, Subscription};

        spelter::declare! {
            pub Till: Worker<()> = Worker::new("Till").handler(super::super::serve).runs::<Refund>();
            pub Idle: Worker<()> = Worker::new("Idle").handler(super::super::serve);
            pub Runs: Queue<Run<Refund>> = Queue::new("Runs");
            pub Failed: Subscription = |cx: &Scope| {
                Subscription::of::<Refund, Till, Runs>(cx, "Failed", [Change::Errored])
            };
            pub Lost: Subscription = |cx: &Scope| {
                Subscription::of::<Refund, Idle, Runs>(cx, "Lost", [Change::Errored])
            };
        }

        async fn watch(_: &(), _: Batch<Runs>) -> spelter::Result<()> {
            Ok(())
        }

        #[tokio::test]
        async fn a_subscription_comes_after_its_workflow_and_goes_before_its_queue() {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let options = Options::stage("prod");
            let at = |writes: &[String], prefix: &str| {
                let found = writes.iter().position(|write| write.starts_with(prefix));
                found.unwrap_or_else(|| panic!("no {prefix} in {writes:?}"))
            };
            let program = |heard: bool| {
                app(&server, &state, move |cx| {
                    if heard {
                        cx.add(Failed);
                        cx.add(Worker::new("Watch").handler(watch));
                    }
                })
            };
            built(program(true).deploy(&options)).await.unwrap();
            let till = script(&account, "web-till-prod-");
            let named = format!("{till}-refund");
            let made = writes(&account);
            let subscribed = at(&made, "POST event_subscriptions/");
            assert!(at(&made, &format!("PUT workflows/{named}")) < subscribed);
            assert!(at(&made, "POST queues") < subscribed, "{made:?}");
            {
                let account = account.lock().unwrap();
                let held = &account.plain["event_subscriptions/subscriptions"][0];
                assert_eq!(held["source"]["workflow_name"], named);
                let queue = account.queues.keys().next().unwrap();
                assert_eq!(held["destination"]["queue_id"], *queue);
            }
            assert!(built(program(true).plan(&options)).await.unwrap().is_noop());
            built(program(false).deploy(&options)).await.unwrap();
            let gone = writes(&account)[made.len()..].to_vec();
            let unsubscribed = at(&gone, "DELETE event_subscriptions/");
            assert!(unsubscribed < at(&gone, "DELETE queues/"), "{gone:?}");
            assert!(
                unsubscribed < at(&gone, &format!("DELETE workflows/{named}")),
                "{gone:?}"
            );
        }

        #[tokio::test]
        async fn a_workflow_its_worker_does_not_run_is_refused_before_anything_is_planned() {
            let (server, _) = simulator::account().await;
            let lost = app(&server, &MemoryState::new(), |cx| {
                cx.add(Lost);
            });
            let refused = built(lost.plan(&Options::stage("prod"))).await;
            let refused = refused.map(|_| ()).unwrap_err().to_string();
            assert!(
                refused.contains("the subscription Lost hears the workflow Refund of the Worker Idle, which does not run it; run it there with .runs(), or name the Worker that does"),
                "{refused}"
            );
        }
    }

    #[tokio::test]
    async fn a_worker_that_runs_one_more_workflow_uploads_its_code_again() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = move |gate: bool| {
            app(&server, &state, move |cx| {
                let plain = Worker::new("Plain").handler(super::serve).runs::<Refund>();
                cx.add(if gate { plain.runs::<Gate>() } else { plain });
            })
        };
        built(program(false).deploy(&options)).await.unwrap();
        let plain = script(&account, "web-plain-prod-");
        let before = writes(&account).len();
        built(program(true).deploy(&options)).await.unwrap();
        let writes = writes(&account)[before..].to_vec();
        assert!(
            at(&writes, &format!("PUT workers/scripts/{plain}"))
                < at(&writes, &format!("PUT workflows/{plain}-gate")),
            "{writes:?}"
        );
    }

    #[tokio::test]
    async fn a_workflow_goes_with_its_instances_only_on_the_programs_word() {
        let taken = "its 105 instances: 2 running, 1 waiting, 102 finished and kept until their retention ends";
        for whole in [false, true] {
            let (server, account) = simulator::account().await;
            let state = MemoryState::new();
            let options = Options::stage("prod");
            let program = move |runs: bool, destroy: bool| {
                app(&server, &state, move |cx| {
                    if runs {
                        let worker = Worker::new("Shop").handler(shop).runs::<Checkout>();
                        cx.add(if destroy { worker.destroy() } else { worker });
                    } else if !whole {
                        let worker = Worker::new("Shop").handler(super::serve).runs::<Refund>();
                        cx.add(if destroy { worker.destroy() } else { worker });
                    }
                })
            };
            built(program(true, false).deploy(&options)).await.unwrap();
            let hosted = script(&account, "web-shop-prod-");
            let named = format!("{hosted}-checkout");
            instances(
                &account,
                &named,
                &[
                    ("running", 2),
                    ("waiting", 1),
                    ("complete", 101),
                    ("errored", 1),
                ],
            );
            let before = writes(&account).len();
            let refused = built(program(false, false).deploy(&options)).await;
            let refused = refused.unwrap_err().to_string();
            assert!(
                refused.contains(taken) && refused.contains(".destroy()"),
                "{refused}"
            );
            assert_eq!(writes(&account).len(), before);
            assert_eq!(workflows(&account).len(), 1);
            if whole {
                built(program(true, true).deploy(&options)).await.unwrap();
            }
            let plan = built(program(false, true).plan(&options)).await.unwrap();
            let text = plan.to_string();
            assert_eq!(text.matches(taken).count(), 1, "{plan}");
            if !whole {
                assert!(
                    text.contains("\n    makes the workflow Refund\n")
                        && !text.contains("deletes the workflow"),
                    "{plan}"
                );
            }
            built(program(false, true).deploy(&options)).await.unwrap();
            let writes = writes(&account);
            let deleted = at(&writes, &format!("DELETE workflows/{named}"));
            let script_write = match whole {
                false => format!("PUT workers/scripts/{hosted}"),
                true => format!("DELETE workers/workers/{hosted}"),
            };
            let last = writes.iter().rposition(|w| *w == script_write).unwrap();
            assert!(deleted < last, "{writes:?}");
            let left: Vec<String> = workflows(&account).into_iter().map(|w| w.0).collect();
            match whole {
                false => assert_eq!(left, [format!("{hosted}-refund")]),
                true => assert!(left.is_empty() && account.lock().unwrap().scripts.is_empty()),
            }
        }
    }

    #[tokio::test]
    async fn a_workflow_without_instances_goes_without_a_word() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        built(
            app(&server, &state, |cx| {
                cx.resolve::<Shop>();
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        built(
            app(&server, &state, |cx| {
                cx.add(Worker::new("Shop").handler(super::serve));
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        assert!(workflows(&account).is_empty());
        built(
            app(&server, &state, |cx| {
                cx.resolve::<Shop>();
            })
            .deploy(&options),
        )
        .await
        .unwrap();
        built(app(&server, &state, |_| {}).destroy(&options))
            .await
            .unwrap();
        assert!(account.lock().unwrap().scripts.is_empty() && workflows(&account).is_empty());
    }

    #[tokio::test]
    async fn a_deploy_cut_short_around_its_workflows_finishes_on_the_next_deploy() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = move |runs: bool| {
            app(&server, &state, move |cx| match runs {
                true => {
                    cx.resolve::<Shop>();
                }
                false => {
                    let shop = Worker::new("Shop").handler(super::serve).runs::<Refund>();
                    cx.add(shop.destroy());
                }
            })
        };
        account.lock().unwrap().fail_once = Some("PUT workflows/".to_owned());
        built(program(true).deploy(&options)).await.unwrap_err();
        let hosted = script(&account, "web-shop-prod-");
        assert!(workflows(&account).is_empty());
        built(program(true).deploy(&options)).await.unwrap();
        let named = format!("{hosted}-checkout");
        assert_eq!(
            workflows(&account),
            [(named.clone(), "Checkout".to_owned(), hosted.clone())]
        );
        instances(&account, &named, &[("waiting", 1)]);
        account.lock().unwrap().fail_once = Some(format!("PUT workers/scripts/{hosted}"));
        built(program(false).deploy(&options)).await.unwrap_err();
        assert!(workflows(&account).is_empty());
        let plan = built(program(false).plan(&options)).await.unwrap();
        let text = plan.to_string();
        assert!(
            text.contains("\n    makes the workflow Refund\n")
                && !text.contains("deletes the workflow"),
            "{plan}"
        );
        built(program(false).deploy(&options)).await.unwrap();
        assert_eq!(
            workflows(&account),
            [(format!("{hosted}-refund"), "Refund".to_owned(), hosted)]
        );
    }

    #[tokio::test]
    async fn a_worker_deletion_cut_short_after_its_workflows_went_finishes_on_the_next_destroy() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let program = || {
            app(&server, &state, |cx| {
                cx.add(
                    Worker::new("Shop")
                        .handler(shop)
                        .runs::<Checkout>()
                        .destroy(),
                );
            })
        };
        built(program().deploy(&options)).await.unwrap();
        let hosted = script(&account, "web-shop-prod-");
        instances(&account, &format!("{hosted}-checkout"), &[("running", 1)]);
        account.lock().unwrap().fail_once = Some(format!("DELETE workers/workers/{hosted}"));
        let empty = || app(&server, &state, |_| {});
        built(empty().destroy(&options)).await.unwrap_err();
        assert!(workflows(&account).is_empty());
        assert!(account.lock().unwrap().scripts.contains_key(&hosted));
        let plan = built(empty().plan_destroy(&options)).await.unwrap();
        assert!(!plan.to_string().contains("instance"), "{plan}");
        built(empty().destroy(&options)).await.unwrap();
        assert!(account.lock().unwrap().scripts.is_empty());
    }

    #[tokio::test]
    async fn a_workflow_whose_worker_was_deleted_elsewhere_keeps_its_instances_until_a_destroy() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let (server, state) = (&server, &state);
        let mut options = Options::stage("prod");
        let program = move |destroy: bool| {
            app(server, state, move |cx| {
                let worker = Worker::new("Shop").handler(shop).runs::<Checkout>();
                cx.add(if destroy { worker.destroy() } else { worker });
            })
        };
        built(program(false).deploy(&options)).await.unwrap();
        let hosted = script(&account, "web-shop-prod-");
        let named = format!("{hosted}-checkout");
        instances(&account, &named, &[("waiting", 1)]);
        account.lock().unwrap().scripts.remove(&hosted);
        let drift = built(program(false).drift(&options)).await.unwrap();
        assert_eq!(drift.resources["Shop"], spelter::Drift::Missing);
        let refused = built(program(false).plan_destroy(&options))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("its 1 instance: 1 waiting"),
            "{refused}"
        );
        options.force = true;
        built(program(true).deploy(&options)).await.unwrap();
        options.force = false;
        assert!(account.lock().unwrap().scripts.contains_key(&hosted));
        let kept = account.lock().unwrap().workflows[&named].instances.len();
        assert_eq!(kept, 1);
        account.lock().unwrap().scripts.remove(&hosted);
        built(app(server, state, |_| {}).destroy(&options))
            .await
            .unwrap();
        assert!(workflows(&account).is_empty());
    }

    #[tokio::test]
    async fn a_worker_runs_and_reaches_only_workflows_it_can() {
        let (server, _account) = simulator::account().await;
        let options = Options::stage("prod");
        let refusals = [
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.add(Worker::new("Shop").handler(shop));
                }),
                "the binding CHECKOUT reaches the workflow Checkout, which this Worker does not run; run it with .runs(), or bind it with workflows::On<W> from the Worker that does",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.add(Worker::new("Shop").handler(super::serve));
                    cx.add(Worker::new("Front").handler(front));
                }),
                "the binding SHOP_CHECKOUT reaches the workflow Checkout of the Worker Shop, which does not run it; run it there with .runs(), or bind the Worker that does",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.add(Worker::new("Odd").handler(super::serve).runs::<Odd>());
                }),
                "the workflow \"Check-out\" needs a name of letters, digits and '_', not starting with a digit",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    let twice = Worker::new("Twice").handler(super::serve).runs::<Refund>();
                    cx.add(twice.runs::<Refund>());
                }),
                "the Worker runs two workflows named Refund",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    let twin = Worker::new("Twin").handler(super::serve).runs::<Refund>();
                    cx.add(twin.runs::<Shout>());
                }),
                "the Worker runs the workflows Refund and REFUND, which Cloudflare would give one name, since it names a workflow in lower case: rename one of them",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    let gate = Worker::new("Gate").handler(super::serve).runs::<Gate>();
                    cx.add(gate.hosts::<Turnstile>());
                }),
                "the Worker exports Gate both as a Durable Object class and as a workflow; rename one of them",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    let shop = Worker::new("Shop").handler(shop).runs::<Checkout>();
                    cx.add(shop.compatibility_date("2024-10-21"));
                }),
                "the Worker runs or binds a workflow, which needs a compatibility date of 2024-10-22 or later, and it has 2024-10-21: write .compatibility_date(\"2024-10-22\") or a later date",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.resolve::<Shop>();
                    let front = Worker::new("Front").handler(front);
                    cx.add(front.compatibility_date("2024-10-21"));
                }),
                "the Worker runs or binds a workflow, which needs a compatibility date of 2024-10-22 or later, and it has 2024-10-21",
            ),
            (
                app(&server, &MemoryState::new(), |cx| {
                    cx.add(Worker::new("Long").handler(super::serve).runs::<Lengthy>());
                }),
                "-aworkflowwhosenamerunsonforfartoolongforcloudflare, 77 characters, and Cloudflare allows 64: give the workflow, the stack or the Worker a shorter name",
            ),
        ];
        for (app, says) in refusals {
            let refused = built(app.plan(&options)).await.unwrap_err().to_string();
            assert!(refused.contains(says), "{refused}");
        }
        let fine = app(&server, &MemoryState::new(), |cx| {
            let shop = Worker::new("Shop").handler(shop).runs::<Checkout>();
            cx.add(shop.compatibility_date("2024-10-22"));
        });
        built(fine.plan(&options)).await.unwrap();
    }

    #[tokio::test]
    async fn a_workflow_registered_by_a_cut_short_update_goes_on_the_next_deploy_or_destroy() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let (server, state) = (&server, &state);
        let options = Options::stage("prod");
        let program = move |gate: bool, destroy: bool| {
            app(server, state, move |cx| {
                let plain = Worker::new("Plain").handler(super::serve).runs::<Refund>();
                let plain = if gate { plain.runs::<Gate>() } else { plain };
                cx.add(if destroy { plain.destroy() } else { plain });
            })
        };
        built(program(false, false).deploy(&options)).await.unwrap();
        let plain = script(&account, "web-plain-prod-");
        let gate = format!("{plain}-gate");
        let (account, options) = (&account, &options);
        let cut_short = |destroy: bool| {
            let failing = format!("GET workers/scripts/{plain}/schedules");
            let gate = gate.clone();
            async move {
                account.lock().unwrap().fail_once = Some(failing);
                built(program(true, destroy).deploy(options))
                    .await
                    .unwrap_err();
                instances(account, &gate, &[("waiting", 1)]);
            }
        };
        cut_short(false).await;
        let refused = built(program(false, false).deploy(options)).await;
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.contains("its 1 instance: 1 waiting") && refused.contains(".destroy()"),
            "{refused}"
        );
        let plan = built(program(false, true).plan(options)).await.unwrap();
        let text = plan.to_string();
        assert_eq!(
            text.matches("its 1 instance: 1 waiting").count(),
            1,
            "{plan}"
        );
        built(program(false, true).deploy(options)).await.unwrap();
        let refund = (
            format!("{plain}-refund"),
            "Refund".to_owned(),
            plain.clone(),
        );
        assert_eq!(workflows(account), [refund]);
        cut_short(true).await;
        built(app(server, state, |_| {}).destroy(options))
            .await
            .unwrap();
        assert!(account.lock().unwrap().scripts.is_empty());
        assert_eq!(workflows(account), []);
    }

    #[tokio::test]
    async fn a_workflow_made_by_hand_on_the_script_is_named_as_cloudflare_names_it() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let (server, state) = (&server, &state);
        let options = Options::stage("prod");
        let program = move |cpu_ms: u32| {
            app(server, state, move |cx| {
                let plain = Worker::new("Plain").handler(super::serve).runs::<Refund>();
                cx.add(plain.cpu_ms(cpu_ms));
            })
        };
        built(program(50).deploy(&options)).await.unwrap();
        let plain = script(&account, "web-plain-prod-");
        let ghost = format!("{plain}-ghost");
        let by_hand = simulator::Workflow {
            class_name: "Refund".to_owned(),
            script_name: plain,
            instances: Default::default(),
        };
        (account.lock().unwrap().workflows).insert(ghost.clone(), by_hand);
        let plan = built(program(60).plan(&options)).await.unwrap().to_string();
        let said = format!(
            "\n    deletes the workflow {ghost}, which runs the class Refund, and its instances\n"
        );
        assert!(plan.contains(&said), "{plan}");
        assert!(!plan.contains("deletes the workflow Refund"), "{plan}");
    }

    #[tokio::test]
    async fn a_workflow_of_another_worker_is_neither_taken_nor_deleted() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let (server, state) = (&server, &state);
        let options = Options::stage("prod");
        let program = move |gate: bool| {
            app(server, state, move |cx| {
                let plain = Worker::new("Plain").handler(super::serve).runs::<Refund>();
                cx.add(if gate { plain.runs::<Gate>() } else { plain }.destroy());
            })
        };
        built(program(false).deploy(&options)).await.unwrap();
        let plain = script(&account, "web-plain-prod-");
        let gate = format!("{plain}-gate");
        let theirs = simulator::Workflow {
            class_name: "Gate".into(),
            script_name: "someone-else".into(),
            instances: [("i".to_owned(), "running".to_owned())].into(),
        };
        account
            .lock()
            .unwrap()
            .workflows
            .insert(gate.clone(), theirs);
        let before = writes(&account).len();
        let refused = built(program(true).deploy(&options)).await.unwrap_err();
        assert!(
            refused.to_string().contains(&format!("Cloudflare has a workflow {gate} that runs in the Worker someone-else, so the workflow Gate of this Worker cannot take its name: give it another NAME")),
            "{refused}"
        );
        assert_eq!(writes(&account).len(), before);
        built(app(server, state, |_| {}).destroy(&options))
            .await
            .unwrap();
        let left = workflows(&account);
        assert_eq!(left, [(gate, "Gate".to_owned(), "someone-else".to_owned())]);
    }

    #[tokio::test]
    async fn a_saved_plan_does_not_delete_instances_that_appeared_after_it() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let (server, state) = (&server, &state);
        let options = Options::stage("prod");
        let program = move |gate: bool| {
            app(server, state, move |cx| {
                let plain = Worker::new("Plain").handler(super::serve).runs::<Refund>();
                cx.add(if gate { plain.runs::<Gate>() } else { plain });
            })
        };
        built(program(true).deploy(&options)).await.unwrap();
        let plain = script(&account, "web-plain-prod-");
        let gate = format!("{plain}-gate");
        let (_, saved) = built(program(false).save_plan(&options)).await.unwrap();
        instances(&account, &gate, &[("waiting", 1)]);
        let applied = built(program(false).apply_saved(&saved, saved.digest(), false)).await;
        assert!(
            applied.is_err(),
            "deleted {gate} and its new instance: {:?}",
            workflows(&account)
        );
        account
            .lock()
            .unwrap()
            .workflows
            .get_mut(&gate)
            .unwrap()
            .instances
            .clear();
        let (_, saved) = built(program(true).review_destroy(&options)).await.unwrap();
        instances(&account, &gate, &[("running", 1)]);
        let destroyed = built(program(true).apply_saved(&saved, saved.digest(), false)).await;
        assert!(
            destroyed.is_err(),
            "destroyed {gate} and its new instance: {:?}",
            workflows(&account)
        );
        account.lock().unwrap().scripts.remove(&plain);
        account
            .lock()
            .unwrap()
            .workflows
            .get_mut(&gate)
            .unwrap()
            .instances
            .clear();
        let (_, saved) = built(program(true).review_destroy(&options)).await.unwrap();
        instances(&account, &gate, &[("running", 1)]);
        let gone = built(program(true).apply_saved(&saved, saved.digest(), false)).await;
        assert!(
            gone.is_err(),
            "script gone: deleted {gate} and its new instance: {:?}",
            workflows(&account)
        );
        assert_eq!(workflows(&account).len(), 2);
    }
}
