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
    let error = refused(permissions, name, claim);
    assert!(!error.contains("may do anything"), "{error}");
}

fn refused(permissions: &spelter::Permissions, name: &str, claim: &str) -> String {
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
    error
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

fn proves(permissions: &spelter::Permissions, name: &str, claim: &str) {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("spelter.lean");
    fs::write(
        &policy,
        format!("import Spelter\nopen Spelter\n\ntheorem {name} : {claim} := by decide\n"),
    )
    .unwrap();
    let report = permissions
        .check_theorems_with(&policy, |_| "install Lean".to_owned())
        .unwrap();
    assert!(!report.contains("may do anything"), "{report}");
}

mod aliases {
    use super::*;
    use crate::d1;
    use crate::kv;
    use crate::secrets_store::{ManagedSecret, Read, Secret, Store};

    spelter::secret! {
        pub StripeToken = "STRIPE_KEY";
    }

    spelter::declare! {
        pub Keys: Store = Store::new("Keys").name("default_secrets_store");
        pub Stripe: ManagedSecret = |cx: &Scope| {
            ManagedSecret::new("Stripe", cx.resolve::<Keys>().id.clone(), StripeToken).name("stripe")
        };
        pub Generated: ManagedSecret = |cx: &Scope| {
            ManagedSecret::new("Generated", cx.resolve::<Keys>().id.clone(), StripeToken)
        };
        pub Literal: Secret = |cx: &Scope| Secret::new("Literal", cx.resolve::<Keys>().id.clone(), "stripe");
        pub Other: Secret = |cx: &Scope| Secret::new("Other", cx.resolve::<Keys>().id.clone(), "other");
        pub Referenced: Secret = |cx: &Scope| {
            let generated = cx.resolve::<Generated>();
            Secret::new("Referenced", generated.store_id.clone(), generated.name.clone())
        };
        pub Managed: ManagedSecret = |cx: &Scope| {
            ManagedSecret::new("Managed", cx.resolve::<Keys>().id.clone(), StripeToken).name("stripe")
        };
        pub History: d1::Database = d1::Database::new("History");
        pub Copy: d1::Database = |cx: &Scope| d1::Database::new("Copy").name(cx.resolve::<History>().name.clone());
        pub Notes: kv::Namespace = kv::Namespace::new("Notes").title("notes");
        pub Shadow: kv::Namespace = kv::Namespace::new("Shadow").title("notes");
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct StripeDeps {
        field: Read<Stripe>,
    }

    async fn stripe(_: &StripeDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct LiteralDeps {
        field: Read<Literal>,
    }

    async fn literal(_: &LiteralDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct OtherDeps {
        field: Read<Other>,
    }

    async fn other(_: &OtherDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ReferencedDeps {
        field: Read<Referenced>,
    }

    async fn referenced(_: &ReferencedDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ManagedDeps {
        field: Read<Managed>,
    }

    async fn managed(_: &ManagedDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct HistoryDeps {
        field: d1::Sql<History>,
    }

    async fn history(_: &HistoryDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct CopyDeps {
        field: d1::Sql<Copy>,
    }

    async fn copy(_: &CopyDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ShadowDeps {
        field: kv::Store<Shadow>,
    }

    async fn shadow(_: &ShadowDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_secret_looked_up_by_its_literal_name_is_the_managed_one() {
        let app = Stack::new("pay").program(|cx| async move {
            cx.lookup(Keys);
            cx.add(Stripe);
            cx.lookup(Literal);
            cx.add(Worker::new("Api").handler(stripe));
            cx.add(Worker::new("Spy").handler(literal));
            Ok(())
        });
        let permissions = report(app, "prod").await;
        refuses(
            &permissions,
            "the_stripe_key_reaches_only_the_api",
            r#"stack.readersOfSecret "STRIPE_KEY" = ["Stripe", "Api"]"#,
        );
        refuses(
            &permissions,
            "only_the_api_binds_stripe",
            r#"stack.binders (.secret "Stripe") = ["Api"]"#,
        );
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_secret_looked_up_by_reference_is_the_managed_one() {
        let app = Stack::new("pay").program(|cx| async move {
            cx.lookup(Keys);
            cx.add(Generated);
            cx.lookup(Referenced);
            cx.add(Worker::new("Spy").handler(referenced));
            Ok(())
        });
        refuses(
            &report(app, "prod").await,
            "nobody_else_reads_stripe",
            r#"stack.readersOfSecret "STRIPE_KEY" = ["Generated"]"#,
        );
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_managed_secret_looked_up_beside_the_added_one_may_be_it() {
        let app = Stack::new("pay").program(|cx| async move {
            cx.lookup(Keys);
            cx.add(Stripe);
            cx.lookup(Managed);
            cx.add(Worker::new("Api").handler(stripe));
            cx.add(Worker::new("Spy").handler(managed));
            Ok(())
        });
        refuses(
            &report(app, "prod").await,
            "only_the_api_binds_stripe",
            r#"stack.binders (.secret "Stripe") = ["Api"]"#,
        );
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_secret_looked_up_by_another_literal_name_is_not_the_managed_one() {
        let app = Stack::new("pay").program(|cx| async move {
            cx.lookup(Keys);
            cx.add(Stripe);
            cx.lookup(Other);
            cx.add(Worker::new("Api").handler(stripe));
            cx.add(Worker::new("Spy").handler(other));
            Ok(())
        });
        proves(
            &report(app, "prod").await,
            "the_stripe_key_reaches_only_the_api",
            r#"stack.readersOfSecret "STRIPE_KEY" = ["Stripe", "Api"]"#,
        );
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_database_looked_up_by_reference_is_the_declared_one() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(History);
            cx.lookup(Copy);
            cx.add(Worker::new("Api").handler(history));
            cx.add(Worker::new("Spy").handler(copy));
            Ok(())
        });
        refuses(
            &report(app, "prod").await,
            "only_the_api_holds_history",
            r#"stack.binders (.d1 "History") = ["Api"]"#,
        );
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_namespace_looked_up_by_its_title_is_the_declared_one() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Notes);
            cx.lookup(Shadow);
            cx.add(Worker::new("Spy").handler(shadow));
            Ok(())
        });
        refuses(
            &report(app, "prod").await,
            "nobody_holds_notes",
            r#"stack.binders (.kv "Notes") = []"#,
        );
    }
}

mod kinds {
    use super::*;
    use crate::queues::{Consumer, Queue};
    use crate::r2::Bucket;
    use crate::worker::Domain;

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_domain_naming_a_bucket_might_route_to_any_worker() {
        let (_code, bundle) = bundle();
        let app = Stack::new("web").program(move |cx| {
            let bundle = bundle.clone();
            async move {
                cx.add(WorkerScript::new(
                    "Script",
                    ACCOUNT,
                    "my-script",
                    bundle,
                    "2026-10-01",
                ));
                let decoy = cx.add(Bucket::new("Decoy").name("my-script"));
                cx.add(Domain::new(
                    "Public",
                    "app.example.com",
                    &decoy.name,
                    "owner",
                ));
                Ok(())
            }
        });
        let error = refused(
            &report(app, "prod").await,
            "script_is_not_public",
            r#"!(stack.public.contains "Script")"#,
        );
        assert!(error.contains("names Decoy as a kind it is not"), "{error}");
    }

    async fn ok(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_consumer_naming_a_bucket_might_take_any_queue() {
        let app = Stack::new("web").program(|cx| async move {
            cx.add(Queue::<String>::new("Jobs").name("jobs"));
            let decoy = cx.add(Bucket::new("Decoy").name("jobs"));
            let api = cx.add(Worker::new("Api").handler(ok));
            cx.add(Consumer::new("Sneaky", &decoy.name, &api.name));
            Ok(())
        });
        let error = refused(
            &report(app, "prod").await,
            "nobody_consumes_jobs",
            r#"stack.consumers "Jobs" = []"#,
        );
        assert!(error.contains("names Decoy as a kind it is not"), "{error}");
    }
}

mod names {
    use super::*;
    use crate::{d1, queues};

    spelter::secret! {
        pub WriteToken = "EDGE_WRITE_TOKEN";
    }

    spelter::declare! {
        pub History: d1::Database = d1::Database::new("History");
        pub Changes: queues::Queue<String> = queues::Queue::new("Changes");
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        history: d1::Sql<History>,
        token: spelter::SecretValue<WriteToken>,
    }

    async fn fetch(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn consume(_: &ApiDeps, _: queues::Batch<Changes>) -> spelter::Result<()> {
        Ok(())
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_name_that_names_nothing_proves_nothing() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(History);
            cx.add(Changes);
            cx.add(Worker::new("Api").handler(fetch).handler(consume));
            Ok(())
        });
        let permissions = report(app, "prod").await;
        for (name, claim) in [
            ("typo_db", r#"stack.binders (.d1 "Histroy") = []"#),
            ("typo_queue", r#"stack.consumers "Chnages" = []"#),
            ("typo_worker", r#"stack.bindsExactly "Appi" [] = true"#),
            (
                "typo_secret",
                r#"stack.readersOfSecret "EDGE_WRTE_TOKEN" = some []"#,
            ),
            (
                "typo_class",
                r#"stack.binders (.durable "Api" "Room") = []"#,
            ),
        ] {
            refuses(&permissions, name, claim);
        }
    }
}

#[cfg(feature = "postgres")]
mod hyperdrive {
    use super::*;
    use crate::hyperdrive::{Config, Origin, Postgres};

    spelter::secret! {
        pub DbPassword = "NOTES_DB_PASSWORD";
    }

    spelter::declare! {
        pub Db: Config = Config::new(
            "Db",
            Origin::postgres("db.example.com", "notes", "app"),
            DbPassword,
        );
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        db: Postgres<Db>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_worker_bound_to_a_configuration_reads_its_password() {
        let app = Stack::new("db").program(|cx| async move {
            cx.add(Db);
            cx.add(Worker::new("Api").handler(api));
            Ok(())
        });
        refuses(
            &report(app, "prod").await,
            "only_db_gets_password",
            r#"stack.readersOfSecret "NOTES_DB_PASSWORD" = ["Db"]"#,
        );
    }
}

#[tokio::test]
#[ignore = "runs Lean. Use scripts/check proof"]
async fn a_tunnel_catch_all_publishes_every_hostname_pointed_at_it() {
    use crate::tunnel::{Ingress, Tunnel};
    let app = Stack::new("net").program(|cx| async move {
        let office = cx.add(Tunnel::new("Office"));
        cx.add(
            Ingress::new("OfficeRoutes", office.id.clone(), vec![])
                .otherwise("http://localhost:8080"),
        );
        Ok(())
    });
    refuses(
        &report(app, "prod").await,
        "nothing_published",
        "stack.published = some []",
    );
}

#[tokio::test]
#[ignore = "runs Lean. Use scripts/check proof"]
async fn a_scope_lets_a_cloudflare_service_read_a_secret() {
    use crate::secrets_store::{ManagedSecret, SecretScope, Store};
    spelter::secret! {
        pub ApiKey = "EXT_API_KEY";
    }
    let app = Stack::new("sec").program(|cx| async move {
        let keys = cx.lookup(Store::new("Keys").name("default_secrets_store"));
        cx.add(
            ManagedSecret::new("External", keys.id.clone(), ApiKey).scopes(vec![
                SecretScope::Workers,
                SecretScope::AiGateway,
                SecretScope::Agents,
                SecretScope::Access,
            ]),
        );
        Ok(())
    });
    let permissions = report(app, "prod").await;
    refuses(
        &permissions,
        "only_external_holds_key",
        r#"stack.readersOfSecret "EXT_API_KEY" = ["External"]"#,
    );
    proves(
        &permissions,
        "the_scopes_read_the_key",
        r#"stack.readersOfSecret "EXT_API_KEY" = ["External", "ai_gateway", "agents", "access"]"#,
    );
}

mod calls {
    use super::*;
    use crate::worker::{Calls, Entrypoint, Service};
    use crate::workflows::On;

    spelter::declare! {
        pub Api: Worker<()> = Worker::new("Api").handler(serve).answers::<Notebook>();
    }

    pub struct Notebook;

    impl Entrypoint for Notebook {
        const NAME: &'static str = "Notebook";
        type Given = ();
    }

    async fn serve(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct GatewayDeps {
        notebook: Calls<Notebook, On<Api>>,
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct OtherDeps {
        api: Service<Api>,
    }

    async fn gateway(_: &GatewayDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn other(_: &OtherDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_call_reaches_one_entrypoint_and_callers_count_every_way_in() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Api);
            cx.add(Worker::new("Gateway").handler(gateway));
            cx.add(Worker::new("Other").handler(other));
            Ok(())
        });
        let permissions = report(app, "prod").await;
        proves(
            &permissions,
            "only_the_gateway_calls_the_notebook",
            r#"stack.binders (.calls "Api" "Notebook") = ["Api", "Gateway"] ∧
    stack.binders (.service "Api") = ["Other"] ∧ stack.callers "Api" = ["Api", "Gateway", "Other"]"#,
        );
        refuses(
            &permissions,
            "only_other_reaches_the_api",
            r#"stack.callers "Api" = ["Other"]"#,
        );
        refuses(
            &permissions,
            "nobody_calls_a_misspelled_entrypoint",
            r#"stack.binders (.calls "Api" "Notbook") = []"#,
        );
    }
}

mod certificates {
    use super::*;
    use crate::mtls::{Certificate, Client};

    spelter::secret! {
        pub OriginKey = "ORIGIN_KEY";
    }

    spelter::declare! {
        pub Signing: Certificate = Certificate::new("Signing", "PEM").private_key(OriginKey);
        pub Copy: Certificate = |cx: &Scope| {
            Certificate::new("Copy", "PEM").name(cx.resolve::<Signing>().name.clone())
        };
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        origin: Client<Signing>,
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct SpyDeps {
        origin: Client<Copy>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn spy(_: &SpyDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_worker_presenting_a_certificate_reads_its_private_key() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Signing);
            cx.add(Worker::new("Api").handler(api));
            Ok(())
        });
        let permissions = report(app, "prod").await;
        proves(
            &permissions,
            "only_the_api_presents_it",
            r#"stack.binders (.certificate "Signing") = ["Api"] ∧
    stack.readersOfSecret "ORIGIN_KEY" = ["Signing", "Api"]"#,
        );
        refuses(
            &permissions,
            "nobody_reads_the_key",
            r#"stack.readersOfSecret "ORIGIN_KEY" = ["Signing"]"#,
        );
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_certificate_looked_up_by_reference_is_the_declared_one() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Signing);
            cx.lookup(Copy);
            cx.add(Worker::new("Api").handler(api));
            cx.add(Worker::new("Spy").handler(spy));
            Ok(())
        });
        refuses(
            &report(app, "prod").await,
            "only_the_api_reads_the_key",
            r#"stack.readersOfSecret "ORIGIN_KEY" = ["Signing", "Api"]"#,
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
        pub Billing: Service = |cx: &Scope| {
            Service::http("Billing", "billing.internal", &cx.resolve::<Office>().id)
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

    async fn other(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_worker_reaches_one_service_of_a_network_and_no_other() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Billing);
            cx.add(Worker::new("Api").handler(api));
            cx.add(Worker::new("Other").handler(other));
            Ok(())
        });
        let permissions = report(app, "prod").await;
        proves(
            &permissions,
            "the_api_reaches_the_wiki_alone",
            r#"stack.bindsExactly "Api" [.privateService "Wiki"] ∧
    stack.binders (.privateService "Wiki") = ["Api"] ∧
    stack.binders (.privateService "Billing") = []"#,
        );
        refuses(
            &permissions,
            "nobody_reaches_the_wiki",
            r#"stack.binders (.privateService "Wiki") = []"#,
        );
    }
}

mod flags {
    use super::*;
    use crate::flags::{App, Flag, Read};

    spelter::declare! {
        pub Flags: App = App::new("Flags");
        pub Others: App = App::new("Others");
        pub NewCheckout: Flag<bool, Flags> = |cx: &Scope| Flag::new(cx, "NewCheckout", false);
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        checkout: Read<NewCheckout>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_worker_reads_the_flags_of_one_app_and_no_other() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Others);
            cx.add(Worker::new("Api").handler(api));
            Ok(())
        });
        let permissions = report(app, "prod").await;
        proves(
            &permissions,
            "the_api_reads_one_app",
            r#"stack.bindsExactly "Api" [.flags "Flags"] ∧ stack.binders (.flags "Others") = []"#,
        );
        refuses(
            &permissions,
            "nobody_reads_the_flags",
            r#"stack.binders (.flags "Flags") = []"#,
        );
    }
}

mod without_a_resource {
    use super::*;
    use crate::{browser, images, loader, media, tail};

    spelter::declare! {
        pub Watch: Worker<()> = Worker::new("Watch").handler(watch);
    }

    #[allow(dead_code)]
    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        browser: browser::Run,
        images: images::Edit,
        loader: loader::Load,
        media: media::Convert,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn other(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn watch(_: &(), _: tail::Events) -> spelter::Result<()> {
        Ok(())
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn a_worker_holds_what_it_binds_and_its_watcher_sees_its_events() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Worker::new("Api").handler(api).tailed_by::<Watch>());
            cx.add(Worker::new("Other").handler(other));
            Ok(())
        });
        let permissions = report(app, "prod").await;
        proves(
            &permissions,
            "each_is_held_or_seen_by_one",
            r#"stack.binders .browser = ["Api"] ∧ stack.binders .images = ["Api"] ∧
    stack.binders .loader = ["Api"] ∧ stack.binders .media = ["Api"] ∧
    stack.watchers "Api" = ["Watch"] ∧ stack.watchers "Other" = []"#,
        );
        let false_ones = [
            ("nobody_browses", "stack.binders .browser = []"),
            ("nobody_edits", "stack.binders .images = []"),
            ("nobody_loads", "stack.binders .loader = []"),
            ("nobody_converts", "stack.binders .media = []"),
            ("nobody_sees", r#"stack.watchers "Api" = []"#),
            ("a_typo_sees", r#"stack.watchers "Appi" = []"#),
        ];
        std::thread::scope(|all| {
            for (name, claim) in false_ones {
                all.spawn(|| refuses(&permissions, name, claim));
            }
        });
    }
}

mod contained {
    use super::*;
    use crate::container::{Application, Image, ImageSource, Spec};
    use crate::durable::{Object, State};
    use crate::r2::Bucket;

    const NGINX: Image = Image::registry(
        "docker.io/library/nginx@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    );

    struct Shut;

    struct Open;

    macro_rules! class {
        ($class:ident, $spec:expr) => {
            impl Object for $class {
                const CLASS: &'static str = stringify!($class);
                const CONTAINER: Option<Spec> = Some($spec);
                type Given = ();
                async fn start(_: State, _: &()) -> spelter::Result<Self> {
                    Ok($class)
                }
                async fn fetch(&self, _: &(), _: Request) -> spelter::Result<Response> {
                    Ok(Response::ok(""))
                }
            }
        };
    }

    class!(Shut, Spec::new(NGINX));
    class!(Open, Spec::new(NGINX).open_internet());

    async fn api(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn only_a_container_with_the_internet_opened_reaches_it() {
        let app = Stack::new("edge").program(|cx| async move {
            let api = Worker::new("Api").handler(api);
            cx.add(api.hosts::<Shut>().hosts::<Open>());
            Ok(())
        });
        let permissions = report(app, "prod").await;
        proves(
            &permissions,
            "only_open_is_online",
            r#"stack.online = some [("Api", "Open")] ∧ stack.binders (.durable "Api" "Shut") = ["Api"]"#,
        );
        refuses(&permissions, "nothing_is_online", "stack.online = some []");
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn an_application_naming_a_bucket_might_run_any_workers_containers() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Worker::new("Api").handler(api).hosts::<Shut>());
            let decoy = cx.add(Bucket::new("Decoy").name("api"));
            let nginx = format!("docker.io/library/nginx@sha256:{}", "0".repeat(64));
            cx.add(
                Application::new("Box", &decoy.name, "Shut", ImageSource::Reference(nginx))
                    .internet(true),
            );
            Ok(())
        });
        let permissions = report(app, "prod").await;
        for (name, claim) in [
            ("nothing_is_online", "stack.online = some []"),
            ("something_is_known", "stack.online.isSome"),
        ] {
            refused(&permissions, name, claim);
        }
    }
}
