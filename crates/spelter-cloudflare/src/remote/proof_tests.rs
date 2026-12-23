use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use spelter::prelude::*;
use spelter::{Artifact, Options};

use super::simulator::ACCOUNT;
use super::{Cloudflare, CustomDomain, WorkerScript};
use crate::binding::{Binding, RateLimit};
use crate::container::{Application, Image, ImageSource, InstanceType, Spec};
use crate::cron::Tick;
use crate::durable::{Object, Objects, On, State};
use crate::flags::{App, Flag};
use crate::hyperdrive::{Caching, Origin};
use crate::private;
use crate::secrets_store::{ManagedSecret, Read, SecretScope};
use crate::tunnel::{Ingress, Rule, Tunnel};
use crate::worker::{Calls, Entrypoint, Placement, Request, Response, Service, Worker};
use crate::workflows::{Change, Event, Run, Step, Subscription, Workflow, Workflows};
use crate::{
    ai, analytics, assets, browser, d1, images, kv, loader, media, mtls, queues, r2, ratelimit,
    secrets_store, tail, turnstile, vectorize, version,
};

const ZONE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const STORE: &str = "cccccccccccccccccccccccccccccccc";

spelter::secret! {
    pub Token = "SPELTER_PROOF_TOKEN";
}

spelter::vars! {
    pub Greeting: String = "hello";
}

pub struct Room;

impl Object for Room {
    const CLASS: &'static str = "Room";
    const CONTAINER: Option<Spec> = Some(
        Spec::new(Image::registry("docker.io/library/nginx@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"))
            .instance(InstanceType::Basic)
            .open_internet(),
    );
    type Given = ApiDeps;
    async fn start(_: State, _: &ApiDeps) -> spelter::Result<Self> {
        Ok(Room)
    }
    async fn fetch(&self, _: &ApiDeps, _: Request) -> spelter::Result<Response> {
        Ok(Response::ok(""))
    }
}

pub struct Refund;

impl Workflow for Refund {
    const NAME: &'static str = "Refund";
    type Given = ApiDeps;
    type Params = ();
    type Output = ();
    async fn run(_: &ApiDeps, _: Event<()>, _: &Step<Self>) -> spelter::Result<()> {
        Ok(())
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

spelter::declare! {
    pub Notes: kv::Namespace = kv::Namespace::new("Notes").title("notes").jurisdiction("eu");
    pub Jobs: queues::Queue<String> = queues::Queue::new("Jobs")
        .name("jobs")
        .delivery_delay(5u32)
        .message_retention_period(600u32);
    pub Mail: queues::Queue<String> = queues::Queue::new("Mail");
    pub Failed: queues::Queue<String> = queues::Queue::new("Failed");
    pub Files: r2::Bucket = r2::Bucket::new("Files")
        .name("files")
        .location("weur")
        .storage_class(r2::StorageClass::InfrequentAccess);
    pub Orders: d1::Database = d1::Database::new("Orders")
        .name("orders")
        .location("weur")
        .read_replication(true);
    pub Docs: vectorize::Index = vectorize::Index::new("Docs", 2u32, vectorize::Metric::Cosine)
        .name("docs")
        .description("documents")
        .metadata_indexes(BTreeMap::from([("kind".to_owned(), vectorize::MetadataType::String)]));
    pub Help: ai::SearchInstance = ai::SearchInstance::new("Help")
        .name("help-center")
        .website("docs.example.com")
        .include(["**/docs/**"])
        .exclude(["**/old/**"])
        .sync_interval(3600u32)
        .chunk_size(512u32)
        .chunk_overlap(10u32)
        .index_by(ai::IndexBy::Both)
        .metadata([("team", ai::FieldType::Text)])
        .reranking(true)
        .embedding_model("@cf/baai/bge-m3");
    pub Keys: secrets_store::Store = secrets_store::Store::new("Keys").name("default_secrets_store");
    pub Key: secrets_store::Secret = secrets_store::Secret::new("Key", STORE, "stripe-key");
    pub Stripe: ManagedSecret = ManagedSecret::new("Stripe", STORE, Token)
        .name("stripe")
        .scopes(vec![SecretScope::Workers])
        .comment("payments");
    pub Db: crate::hyperdrive::Config = crate::hyperdrive::Config::new(
        "Db",
        Origin::postgres("db.example.com", "notes", "app").port(6432),
        Token,
    )
    .name("db")
    .caching(Caching::max_age(60))
    .origin_connection_limit(20u32);
    pub Api: Worker<ApiDeps> = Worker::new("Api")
        .compatibility_date("2026-10-01")
        .cpu_ms(50)
        .subrequests(10)
        .logs(true)
        .handler(serve)
        .handler(tick)
        .cron(crate::cron!("0 * * * *"))
        .handler(jobs)
        .batch_size(10)
        .batch_window(2)
        .max_retries(3)
        .retry_delay(5)
        .max_concurrency(2)
        .dead_letter_queue::<Failed>()
        .handler(mail)
        .public()
        .domain("api.example.com")
        .hosts::<Room>()
        .object_updates(crate::durable::Updates::AtOnce)
        .runs::<Refund>()
        .tailed_by::<Watch>()
        .answers::<Ledger>()
        .compatibility_flags(["nodejs_compat"])
        .placement(Placement::Smart);
    pub Watch: Worker<()> = Worker::new("Watch").handler(watch);
    pub Signing: mtls::Certificate = mtls::Certificate::new("Signing", "PEM")
        .private_key(Token)
        .name("signing");
    pub Office: Tunnel = Tunnel::new("Office").name("office");
    pub Wiki: private::Service = |cx: &Scope| {
        private::Service::https("Wiki", "wiki.internal", &cx.resolve::<Office>().id)
            .port(8443)
            .verify(private::Verify::Issuer)
            .authority("ca".to_owned())
            .name("wiki")
    };
    pub Ledgers: private::Postgres = |cx: &Scope| {
        private::Postgres::new("Ledgers", "db.internal", &cx.resolve::<Office>().id)
            .port(6432)
            .verify(private::Verify::Issuer)
            .authority("ca".to_owned())
            .name("ledgers")
    };
    pub Books: crate::hyperdrive::Config = |cx: &Scope| {
        let origin = Origin::private(&cx.resolve::<Ledgers>(), "books", "app");
        crate::hyperdrive::Config::new("Books", origin, Token)
    };
    pub Runs: queues::Queue<Run<Refund>> = queues::Queue::new("Runs");
    pub Flags: App = App::new("Flags").name("flags");
    pub Colour: Flag<String, Flags> = |cx: &Scope| {
        Flag::new(cx, "Colour", "blue".to_owned())
            .key("colour")
            .variant("warm", "red".to_owned())
            .description("Of the button")
    };
    pub RefundRuns: Subscription = |cx: &Scope| {
        Subscription::of::<Refund, Api, Runs>(cx, "RefundRuns", [Change::Errored]).name("runs")
    };
}

#[allow(dead_code)]
#[derive(spelter::Bindings)]
pub struct ApiDeps {
    notes: kv::Store<Notes>,
    jobs: queues::Send<Jobs>,
    files: r2::Objects<Files>,
    orders: d1::Sql<Orders>,
    greeting: spelter::Var<Greeting>,
    token: spelter::SecretValue<Token>,
    key: Read<Key>,
    stripe: Read<Stripe>,
    ai: ai::Run,
    help: ai::Search<Help>,
    pages: ai::Files<Help>,
    docs: vectorize::Vectors<Docs>,
    version: version::Metadata,
    signups: ratelimit::Limiter<Signups>,
    visits: analytics::Write<Visits>,
    rooms: Objects<Room>,
    refunds: Workflows<Refund>,
    browser: browser::Run,
    images: images::Edit,
    loader: loader::Load,
    media: media::Convert,
}

#[allow(dead_code)]
#[derive(spelter::Bindings)]
pub struct GatewayDeps {
    api: Service<Api>,
    rooms: Objects<Room, On<Api>>,
    refunds: Workflows<Refund, crate::workflows::On<Api>>,
    ledger: Calls<Ledger, On<Api>>,
    signing: mtls::Client<Signing>,
    site: assets::Files,
}

pub struct Ledger;

impl Entrypoint for Ledger {
    const NAME: &'static str = "Ledger";
    type Given = ApiDeps;
}

async fn serve(_: &ApiDeps, _: Request) -> spelter::Result<Response> {
    Ok(Response::ok(""))
}

async fn tick(_: &ApiDeps, _: Tick) -> spelter::Result<()> {
    Ok(())
}

async fn jobs(_: &ApiDeps, _: queues::Batch<Jobs>) -> spelter::Result<()> {
    Ok(())
}

async fn mail(_: &ApiDeps, _: queues::Batch<Mail>) -> spelter::Result<()> {
    Ok(())
}

async fn watch(_: &(), _: tail::Events) -> spelter::Result<()> {
    Ok(())
}

async fn front(_: &GatewayDeps, _: Request) -> spelter::Result<Response> {
    Ok(Response::ok(""))
}

async fn everything() -> spelter::Permissions {
    let code = tempfile::tempdir().unwrap();
    fs::write(code.path().join("index.js"), "export default {};").unwrap();
    let bundle = Artifact::from_path(code.path()).unwrap();
    let public = tempfile::tempdir().unwrap();
    fs::write(public.path().join("index.html"), "<p>home</p>").unwrap();
    let directory = public.path().to_path_buf();
    let files = Artifact::from_path(public.path()).unwrap();
    let app = Stack::new("web")
        .provide(Cloudflare::mock("http://127.0.0.1:9".into()).account(ACCOUNT))
        .program(move |cx| {
            let bundle = bundle.clone();
            let directory = directory.clone();
            let files = files.clone();
            async move {
                cx.add(Notes);
                cx.add(Jobs);
                cx.add(Files);
                cx.add(Orders);
                cx.add(Docs);
                cx.add(Help);
                cx.lookup(Keys);
                cx.lookup(Key);
                cx.add(Stripe);
                cx.add(Db);
                cx.add(
                    turnstile::Widget::new(
                        "Signup",
                        vec!["app.example.com".to_owned()],
                        turnstile::Mode::Managed,
                    )
                    .name("signup")
                    .clearance_level(turnstile::Clearance::Managed)
                    .region(turnstile::Region::World),
                );
                cx.add(
                    mtls::Certificate::new("Origin", "PEM")
                        .private_key(Token)
                        .ca(true)
                        .name("origin"),
                );
                cx.add(Wiki);
                cx.add(Books);
                let office = cx.resolve::<Office>();
                cx.add(
                    Ingress::new(
                        "OfficeRoutes",
                        office.id.clone(),
                        vec![Rule::new("wiki.example.com", "http://localhost:8080").path("/docs")],
                    )
                    .otherwise("http_status:404"),
                );
                cx.add(Signing);
                cx.add(RefundRuns);
                cx.add(Colour);
                cx.add(Watch);
                let api = cx.add(Api);
                let name = "ApiIdentity";
                cx.add(crate::identity::Identity::new(
                    name, "Api", &api.name, &api.owner,
                ));
                cx.add(
                    Application::new(
                        "Built",
                        &api.name,
                        "Built",
                        ImageSource::Directory {
                            path: "server".into(),
                        },
                    )
                    .files(Token),
                );
                cx.add(Worker::new("Gateway").assets(directory).handler(front));
                let script = cx.add(
                    WorkerScript::new("Script", ACCOUNT, "script", bundle, "2026-10-01")
                        .assets(files)
                        .logs(true)
                        .workers_dev_subdomain("team")
                        .cpu_ms(20u32)
                        .subrequests(8u32)
                        .with_bindings(script_bindings()),
                );
                cx.add(CustomDomain::new(
                    "Site",
                    &script.service,
                    ZONE,
                    "app.example.com",
                ));
                Ok(())
            }
        });
    app.graph(&Options::stage("prod"))
        .await
        .unwrap()
        .permissions()
}

fn script_bindings() -> BTreeMap<String, Binding> {
    BTreeMap::from([
        ("AI".into(), Binding::Ai {}),
        ("BROWSER".into(), Binding::Browser {}),
        ("IMAGES".into(), Binding::Images {}),
        ("LOADER".into(), Binding::WorkerLoader {}),
        ("MEDIA".into(), Binding::Media {}),
        (
            "HELP".into(),
            Binding::AiSearch {
                instance_name: "help-center".into(),
            },
        ),
        (
            "DOCS".into(),
            Binding::Vectorize {
                index_name: "docs".into(),
            },
        ),
        ("FLAG".into(), Binding::PlainText { text: "on".into() }),
        (
            "ORDERS".into(),
            Binding::D1 {
                database_id: "orders".into(),
            },
        ),
        (
            "NOTES".into(),
            Binding::KvNamespace {
                namespace_id: "notes".into(),
            },
        ),
        (
            "FILES".into(),
            Binding::R2Bucket {
                bucket_name: "files".into(),
            },
        ),
        (
            "JOBS".into(),
            Binding::Queue {
                queue_name: "jobs".into(),
            },
        ),
        (
            "API".into(),
            Binding::Service {
                service: "api".into(),
                entrypoint: None,
            },
        ),
        (
            "LEDGER".into(),
            Binding::Service {
                service: "api".into(),
                entrypoint: Some("Ledger".into()),
            },
        ),
        (
            "SIGNING".into(),
            Binding::MtlsCertificate {
                certificate_id: "signing".into(),
                certificate_name: None,
            },
        ),
        (
            "KEY".into(),
            Binding::SecretsStoreSecret {
                store_id: STORE.into(),
                secret_name: "stripe".into(),
            },
        ),
        ("DB".into(), Binding::Hyperdrive { id: "db".into() }),
        (
            "WIKI".into(),
            Binding::VpcService {
                service_id: "wiki".into(),
            },
        ),
        (
            "FLAGS".into(),
            Binding::Flagship {
                app_id: "flags".into(),
            },
        ),
        (
            "ROOMS".into(),
            Binding::DurableObjectNamespace {
                class_name: "Room".into(),
                script_name: Some("api".into()),
            },
        ),
        ("VERSION".into(), Binding::VersionMetadata {}),
        ("ASSETS".into(), Binding::Assets {}),
        (
            "SIGNUPS".into(),
            Binding::Ratelimit {
                namespace_id: "1001".into(),
                simple: RateLimit {
                    limit: 100,
                    period: 60,
                },
            },
        ),
        (
            "VISITS".into(),
            Binding::AnalyticsEngine {
                dataset: "visits".into(),
            },
        ),
        (
            "REFUNDS".into(),
            Binding::Workflow {
                workflow_name: "refunds".into(),
                class_name: "Refund".into(),
                script_name: Some("api".into()),
            },
        ),
    ])
}

#[tokio::test]
async fn every_kind_the_provider_manages_is_in_the_report() {
    let permissions = everything().await;
    let registered: BTreeSet<_> = spelter::__inventory::iter::<spelter::Registration>
        .into_iter()
        .map(|r| r.kind)
        .filter(|kind| kind.starts_with("Cloudflare."))
        .collect();
    let reported: BTreeSet<_> = permissions
        .resources
        .values()
        .map(|r| r.kind.as_str())
        .collect();
    let missing: Vec<_> = registered.difference(&reported).collect();
    assert!(
        missing.is_empty(),
        "add {missing:?} to this test, with every prop set"
    );
}

const POLICY: &str = r#"import Spelter
open Spelter

def unknown : Statement → Bool
  | .unknown .. => true
  | _ => false

theorem nothing_is_unknown :
    stack.principals.filter (fun p => stack.grants.any fun g => g.id == p && unknown g.statement)
      = [] := by decide

theorem only_the_rooms_of_the_api_run_containers_with_the_internet :
    stack.online = some [("Api", "Room")] := by decide

def disclosed (kind : String) : List String :=
  stack.report.resources.flatMap fun r =>
    match r.subject.kind == kind, r.subject.additional.map Lean.Json.parse with
    | true, some (.ok j) =>
      match ((j.getObjVal? "manages").toOption.getD j).getObj? with
      | .ok fields => fields.toList.map (·.1)
      | .error _ => []
    | _, _ => []

#guard (Cloudflare.inert ++ Cloudflare.granting).all fun (kind, row) =>
  row.all (disclosed kind).contains
#guard ["public", "crons", "events", "classes", "containers", "online", "workflows", "entrypoints"].all (disclosed "Cloudflare.Worker").contains
#guard ["resources", "logs", "workers_dev_subdomain"].all (disclosed "Cloudflare.WorkerScript").contains
#guard ["publicHostname", "zone", "service"].all (disclosed "Cloudflare.CustomDomain").contains
"#;

#[tokio::test]
#[ignore = "runs Lean. Use scripts/check proof"]
async fn lean_reads_every_kind_and_prop() {
    let permissions = everything().await;
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("spelter.lean");
    fs::write(&policy, POLICY).unwrap();
    let report = permissions
        .check_theorems_with(&policy, |_| "install Lean".to_owned())
        .unwrap();
    assert!(!report.contains("error"), "{report}");
}
