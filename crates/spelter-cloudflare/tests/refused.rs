use std::collections::BTreeMap;
use std::fs;

use spelter::prelude::*;
use spelter::{Artifact, Options};
use spelter_cloudflare::Binding;
use spelter_cloudflare::durable::{self, Objects, On, State};
use spelter_cloudflare::queues::Queue;
use spelter_cloudflare::secrets_store::{ManagedSecret, Read, Secret, SecretScope};
use spelter_cloudflare::tunnel::{Ingress, Rule, Tunnel};
use spelter_cloudflare::worker::{Calls, Entrypoint, Request, Response, Service, Worker};
use spelter_cloudflare::{Website, WorkerScript, d1, queues};

const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const STORE_LOWER: &str = "cccccccccccccccccccccccccccccccc";
const STORE_UPPER: &str = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";
const STORE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn check(permissions: &spelter::Permissions, name: &str, claim: &str) -> spelter::Result<String> {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("spelter.lean");
    fs::write(
        &policy,
        format!("import Spelter\nopen Spelter\n\ntheorem {name} : {claim} := by decide\n"),
    )
    .unwrap();
    permissions.check_theorems_with(&policy, |_| "install Lean".to_owned())
}

fn refuses(permissions: &spelter::Permissions, name: &str, claim: &str) {
    let error = check(permissions, name, claim).unwrap_err().to_string();
    assert!(
        error.contains(&format!(
            "{name}: Tactic `decide` proved that the proposition"
        )),
        "{error}"
    );
}

fn proves(permissions: &spelter::Permissions, name: &str, claim: &str) {
    let report = check(permissions, name, claim).unwrap();
    assert!(!report.contains("may do anything"), "{report}");
}

fn dummy_bundle() -> (tempfile::TempDir, Artifact) {
    let code = tempfile::tempdir().unwrap();
    fs::write(code.path().join("index.js"), "export default {};").unwrap();
    let bundle = Artifact::from_path(code.path()).unwrap();
    (code, bundle)
}

mod repro_1 {
    use super::*;

    spelter::secret! {
        pub StripeToken = "STRIPE_KEY";
    }

    spelter::declare! {
        pub Stripe: ManagedSecret = ManagedSecret::new("Stripe", STORE_LOWER, StripeToken)
            .name("stripe")
            .scopes(Output::compute(|| async {
                Ok(vec![
                    SecretScope::Workers,
                    SecretScope::AiGateway,
                    SecretScope::Agents,
                ])
            }));
    }

    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        _stripe: Read<Stripe>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn repro_1_dynamic_scopes_hides_external_cloudflare_services() {
        let app = Stack::new("pay").program(|cx| async move {
            cx.add(Stripe);
            cx.add(Worker::new("Api").handler(api));
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        refuses(
            &perms,
            "ai_gateway_cannot_read_stripe",
            r#"(stack.readersOfSecret "STRIPE_KEY").map (·.contains "ai_gateway") = some false"#,
        );
        refuses(
            &perms,
            "only_stripe_and_api_read_stripe",
            r#"stack.readersOfSecret "STRIPE_KEY" = some ["Api", "Stripe"]"#,
        );
    }
}

mod repro_2 {
    use super::*;

    spelter::secret! {
        pub SharedKey = "SHARED_KEY";
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn repro_2_one_secret_in_two_stores_unknown_drops_literal_ai_gateway_scope() {
        let app = Stack::new("pay").program(|cx| async move {
            cx.add(
                ManagedSecret::new("KeyA", STORE_LOWER, SharedKey)
                    .name("shared")
                    .scopes(vec![SecretScope::Workers, SecretScope::AiGateway]),
            );
            cx.add(
                ManagedSecret::new("KeyB", STORE_B, SharedKey)
                    .name("shared")
                    .scopes(Output::compute(|| async {
                        Ok(vec![SecretScope::Workers, SecretScope::Agents])
                    })),
            );
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        refuses(
            &perms,
            "ai_gateway_cannot_read_shared",
            r#"(stack.readersOfSecret "SHARED_KEY").map (·.contains "ai_gateway") = some false"#,
        );
        refuses(
            &perms,
            "only_keys_read_shared",
            r#"stack.readersOfSecret "SHARED_KEY" = some ["KeyA", "KeyB"]"#,
        );
    }
}

mod repro_3 {
    use super::*;

    spelter::secret! {
        pub StripeToken = "STRIPE_KEY";
    }

    spelter::declare! {
        pub Stripe: ManagedSecret =
            ManagedSecret::new("Stripe", STORE_LOWER, StripeToken).name("stripe");
        pub Alias: Secret = Secret::new("Alias", STORE_UPPER, "stripe");
    }

    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        _stripe: Read<Stripe>,
    }

    #[derive(spelter::Bindings)]
    pub struct SpyDeps {
        _alias: Read<Alias>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn spy(_: &SpyDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn repro_3_uppercase_hex_store_id_bypasses_secret_aliasing() {
        let app = Stack::new("pay").program(|cx| async move {
            cx.add(Stripe);
            cx.lookup(Alias);
            cx.add(Worker::new("Api").handler(api));
            cx.add(Worker::new("Spy").handler(spy));
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        refuses(
            &perms,
            "only_api_reads_stripe",
            r#"stack.readersOfSecret "STRIPE_KEY" = some ["Stripe", "Api"]"#,
        );
        refuses(
            &perms,
            "only_api_binds_stripe",
            r#"stack.binders (.secret "Stripe") = ["Api"]"#,
        );
    }
}

mod repro_7 {
    use super::*;

    spelter::declare! {
        pub Api: Worker<()> = Worker::new("Api").handler(serve);
    }

    async fn serve(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[derive(spelter::Bindings)]
    pub struct GatewayDeps {
        _api: Service<Api>,
    }

    async fn gateway(_: &GatewayDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn repro_7_workerscript_default_entrypoint_omitted_from_service_binders() {
        let (_dir, bundle) = dummy_bundle();
        let app = Stack::new("web").program(move |cx| {
            let bundle = bundle.clone();
            async move {
                cx.add(Api);
                cx.add(Worker::new("Gateway").handler(gateway));
                cx.add(
                    WorkerScript::new("Script", ACCOUNT, "other", bundle, "2026-10-01")
                        .with_bindings(BTreeMap::from([(
                            "API".into(),
                            Binding::Service {
                                service: "web-prod-api".into(),
                                entrypoint: Some("default".into()),
                            },
                        )])),
                );
                Ok(())
            }
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        refuses(
            &perms,
            "only_gateway_calls_api_http",
            r#"stack.binders (.service "Api") = ["Gateway"]"#,
        );
    }
}

mod repro_8 {
    use super::*;

    pub struct Notebook;
    impl Entrypoint for Notebook {
        const NAME: &'static str = "Notebook";
        type Given = ApiDeps;
    }

    struct ExternalCall;
    impl spelter::Bindings<Worker> for ExternalCall {
        type Wiring = ();
        fn grant(_: &Scope) -> spelter::Result<spelter::Grant<Worker, ()>> {
            Ok(
                spelter::Grant::new("External", ()).allow(spelter_cloudflare::Allow::Binding(
                    spelter_cloudflare::Allowed {
                        name: "EXT".into(),
                        binding: Binding::Service {
                            service: "third-party-worker".into(),
                            entrypoint: Some("ExtEntry".into()),
                        },
                    },
                )),
            )
        }
        async fn connect(_: (), _: &spelter_cloudflare::worker::Env) -> spelter::Result<Self> {
            Ok(ExternalCall)
        }
    }

    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        _ext: ExternalCall,
    }

    #[derive(spelter::Bindings)]
    pub struct GatewayDeps {
        _nb: Calls<Notebook, On<Api>>,
    }

    spelter::declare! {
        pub Api: Worker<ApiDeps> = Worker::new("Api").handler(api).answers::<Notebook>();
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn gateway(_: &GatewayDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn repro_8_misspelled_entrypoint_bypasses_fail_closed_when_host_has_literal_call() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(Api);
            cx.add(Worker::new("Gateway").handler(gateway));
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        refuses(
            &perms,
            "typo_entrypoint_passes",
            r#"stack.binders (.calls "Api" "Notbook") = ["Api"]"#,
        );
    }
}

mod check_10 {
    use super::*;

    spelter::declare! {
        pub History: d1::Database = d1::Database::new("History");
    }

    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        _db: d1::Sql<History>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn check_10_two_scopes_isolation() {
        let app = Stack::new("multi").program(|cx| async move {
            let a = cx.scope("a");
            a.add(History);
            a.add(Worker::new("Api").handler(api));
            let b = cx.scope("b");
            b.add(History);
            b.add(Worker::new("Api").handler(api));
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        proves(
            &perms,
            "scopes_are_isolated",
            r#"stack.binders (.d1 "a/History") = ["a/Api"] ∧ stack.binders (.d1 "b/History") = ["b/Api"]"#,
        );
    }
}

mod check_11 {
    use super::*;

    spelter::declare! {
        pub History: d1::Database = d1::Database::new("History").name("prod-db");
        pub Mid: d1::Database = d1::Database::new("Mid").name("prod-db");
        pub Leaf: d1::Database = |cx: &Scope| {
            d1::Database::new("Leaf").name(cx.resolve::<Mid>().name.clone())
        };
    }

    #[derive(spelter::Bindings)]
    pub struct ApiDeps {
        _db: d1::Sql<History>,
    }

    #[derive(spelter::Bindings)]
    pub struct SpyDeps {
        _db: d1::Sql<Leaf>,
    }

    async fn api(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    async fn spy(_: &SpyDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn check_11_lookup_of_lookup_is_caught() {
        let app = Stack::new("edge").program(|cx| async move {
            cx.add(History);
            cx.lookup(Mid);
            cx.lookup(Leaf);
            cx.add(Worker::new("Api").handler(api));
            cx.add(Worker::new("Spy").handler(spy));
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        refuses(
            &perms,
            "only_api_holds_history",
            r#"stack.binders (.d1 "History") = ["Api"]"#,
        );
    }
}

mod check_12 {
    use super::*;

    spelter::declare! {
        pub Q1: Queue<String> = Queue::new("Q1");
        pub Q2: Queue<String> = Queue::new("Q2");
        pub Q2Copy: Queue<String> = |cx: &Scope| {
            Queue::new("Q2Copy").name(cx.resolve::<Q2>().name.clone())
        };
        pub Q3: Queue<String> = Queue::new("Q3");
    }

    async fn c1(_: &(), _: queues::Batch<Q1>) -> spelter::Result<()> {
        Ok(())
    }
    async fn c2(_: &(), _: queues::Batch<Q2Copy>) -> spelter::Result<()> {
        Ok(())
    }
    async fn c3(_: &(), _: queues::Batch<Q3>) -> spelter::Result<()> {
        Ok(())
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn check_12_dlq_cycle_with_lookup_terminates_and_catches_all_three() {
        let app = Stack::new("ring").program(|cx| async move {
            cx.add(Q1);
            cx.add(Q2);
            cx.lookup(Q2Copy);
            cx.add(Q3);
            cx.add(Worker::new("W1").handler(c1).dead_letter_queue::<Q2>());
            cx.add(Worker::new("W2").handler(c2).dead_letter_queue::<Q3>());
            cx.add(Worker::new("W3").handler(c3).dead_letter_queue::<Q1>());
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        proves(
            &perms,
            "all_three_consume_q1",
            r#"stack.consumers "Q1" = ["W1", "W2", "W3"]"#,
        );
    }
}

mod check_13 {
    use super::*;

    spelter::vars! {
        pub Flag: bool = true;
    }

    #[derive(spelter::Bindings)]
    pub struct SiteDeps {
        _flag: spelter::Var<Flag>,
    }

    async fn serve(_: &SiteDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn check_13_website_prod_custom_domain_decodes_as_unknown() {
        let site = Website::new("blog", "example.org", Worker::new("Site").handler(serve));
        let perms = site
            .app()
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        proves(&perms, "only_site_is_public", r#"stack.public = ["Site"]"#);
    }
}

mod check_14 {
    use super::*;

    pub struct RoomObj;
    impl durable::Object for RoomObj {
        const CLASS: &'static str = "Room";
        type Given = ();
        async fn start(_: State, _: &()) -> spelter::Result<Self> {
            Ok(RoomObj)
        }
        async fn fetch(&self, _: &(), _: Request) -> spelter::Result<Response> {
            Ok(Response::ok(""))
        }
    }

    pub struct RoomEntry;
    impl Entrypoint for RoomEntry {
        const NAME: &'static str = "Room";
        type Given = ();
    }

    spelter::declare! {
        pub HostObj: Worker<()> = Worker::new("HostObj").handler(ok).hosts::<RoomObj>();
        pub HostEntry: Worker<()> = Worker::new("HostEntry").answers::<RoomEntry>();
    }

    async fn ok(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[derive(spelter::Bindings)]
    pub struct CallerDeps {
        _obj: Objects<RoomObj, On<HostObj>>,
        _entry: Calls<RoomEntry, On<HostEntry>>,
    }

    async fn caller(_: &CallerDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn check_14_entrypoint_and_class_with_same_name_on_two_workers() {
        let app = Stack::new("same").program(|cx| async move {
            cx.add(HostObj);
            cx.add(HostEntry);
            cx.add(Worker::new("Caller").handler(caller));
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        proves(
            &perms,
            "class_and_entrypoint_are_distinct",
            r#"stack.binders (.durable "HostObj" "Room") = ["Caller", "HostObj"] ∧ stack.binders (.calls "HostEntry" "Room") = ["Caller", "HostEntry"] ∧ stack.binders (.calls "HostObj" "Room") = stack.principals ∧ stack.binders (.durable "HostEntry" "Room") = stack.principals"#,
        );
    }
}

mod check_15 {
    use super::*;

    spelter::declare! {
        pub ApiCopy: Worker<()> = Worker::new("ApiCopy").handler(ok);
    }

    async fn ok(_: &(), _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[derive(spelter::Bindings)]
    pub struct SelfLoopDeps {
        _self_ref: Service<ApiCopy>,
    }

    async fn self_loop(_: &SelfLoopDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }

    #[tokio::test]
    #[ignore = "runs Lean. Use scripts/check proof"]
    async fn check_15_worker_calling_itself_through_lookup_alias() {
        let app = Stack::new("selfie").program(|cx| async move {
            cx.lookup(ApiCopy);
            cx.add(Worker::new("Api").handler(self_loop));
            Ok(())
        });
        let perms = app
            .graph(&Options::stage("prod"))
            .await
            .unwrap()
            .permissions();
        proves(
            &perms,
            "api_calls_itself",
            r#"stack.binders (.service "Api") = ["Api"] ∧ stack.callers "Api" = ["Api"]"#,
        );
    }
}

#[tokio::test]
#[ignore = "runs Lean. Use scripts/check proof"]
async fn repro_9_tunnel_empty_hostname_rule_passes_no_wildcard_check() {
    let app = Stack::new("net").program(|cx| async move {
        let office = cx.add(Tunnel::new("Office"));
        cx.add(Ingress::new(
            "OfficeRoutes",
            office.id.clone(),
            vec![Rule::new("", "http://localhost:8080")],
        ));
        Ok(())
    });
    let perms = app
        .graph(&Options::stage("prod"))
        .await
        .unwrap()
        .permissions();
    refuses(
        &perms,
        "no_wildcard_published",
        r#"stack.published.map (fun ps => ps.all (fun p => p.2 != "*")) = some true"#,
    );
}
