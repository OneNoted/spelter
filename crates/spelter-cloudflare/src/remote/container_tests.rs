use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use spelter::prelude::*;
use spelter::testing::{ProviderFixture, Revision, check_approvals, check_provider};
use spelter::{Action, Artifact, Drift, MemoryState, Options, Result};
use spelter_image::{Architecture, Image};

use super::Cloudflare;
use super::simulator::{self, ACCOUNT, Account, ObjectNamespace};
use crate::container::{Application, EXECUTABLE, Image as Runs, InstanceType, PREBUILT, Spec};
use crate::durable::{Object, State};
use crate::worker::{Request, Response, Worker};

fn executable(says: &str) -> Vec<u8> {
    let mut elf = vec![0; 64 + 56];
    elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
    for (at, value) in [
        (16, 2),
        (18, 62),
        (24, 0x40),
        (32, 64),
        (54, 56),
        (56, 1),
        (64, 1),
    ] {
        elf[at] = value;
    }
    elf.extend_from_slice(says.as_bytes());
    elf
}

fn digest(says: &str) -> String {
    let binary = executable(says);
    let image = Image::pack(&binary, EXECUTABLE, None, Architecture::Amd64, true).unwrap();
    image.manifest.digest
}

#[derive(Clone)]
struct Live {
    base: String,
    account: Arc<Mutex<Account>>,
    dir: Arc<tempfile::TempDir>,
    state: MemoryState,
}

impl Live {
    async fn new() -> (wiremock::MockServer, Self) {
        let (server, account) = simulator::account().await;
        for (id, script) in [("n1", "web"), ("n2", "other")] {
            let namespace = ObjectNamespace {
                script: script.into(),
                class: "Echo".into(),
                use_sqlite: true,
                use_containers: true,
            };
            let mut account = account.lock().unwrap();
            account.namespaces.insert(id.into(), namespace);
            account.containers.reads = Some(1);
        }
        let live = Live {
            base: server.uri(),
            account,
            dir: Arc::new(tempfile::tempdir().unwrap()),
            state: MemoryState::new(),
        };
        (server, live)
    }

    fn cloud(&self) -> Cloudflare {
        Cloudflare::mock(self.base.clone()).account(ACCOUNT)
    }

    fn lock(&self) -> MutexGuard<'_, Account> {
        self.account.lock().unwrap()
    }

    fn application(&self, says: &str) -> Application {
        self.made(says, ("web", "Echo"), digest(says))
    }

    fn made(&self, says: &str, (script, class): (&str, &str), image: String) -> Application {
        let path = self.dir.path().join(says);
        std::fs::write(&path, executable(says)).unwrap();
        Application::new("Echo", script, class, image)
            .executable(Artifact::from_path(&path).unwrap())
    }

    fn app(&self, declare: impl Fn() -> Application + Send + Sync + 'static) -> spelter::App {
        Stack::new("shop")
            .provide(self.cloud())
            .state(self.state.clone())
            .program(move |cx| {
                cx.add(declare());
                async { Ok(()) }
            })
    }

    fn running(&self, says: &str) -> spelter::App {
        let (live, says) = (self.clone(), says.to_owned());
        self.app(move || live.application(&says).max_instances(3u32))
    }

    async fn deploy(&self, says: &str) -> Result<()> {
        let deployed = self.running(says).deploy(&Options::stage("prod")).await;
        deployed.map(drop)
    }

    fn runs(&self) -> Value {
        self.lock().containers.applications[0].clone()
    }

    fn images(&self) -> BTreeMap<String, Vec<String>> {
        let tags = self.lock().containers.registry.tags.clone();
        tags.into_iter()
            .map(|(repository, tags)| (repository, tags.into_values().collect()))
            .collect()
    }

    fn kept(&self) -> Vec<String> {
        let mut kept: Vec<_> = self.images().into_values().flatten().collect();
        kept.sort();
        kept
    }
}

fn percentages(rollout: &Value) -> Vec<u64> {
    let steps = rollout["steps"].as_array().unwrap().iter();
    let percentage = |step: &Value| step["step_size"]["percentage"].as_u64().unwrap();
    steps.map(percentage).collect()
}

fn sorted(says: &[&str]) -> Vec<String> {
    let mut all: Vec<_> = says.iter().map(|says| digest(says)).collect();
    all.sort();
    all
}

#[derive(Clone)]
struct Fixture(Live);

impl ProviderFixture for Fixture {
    type Resource = Application;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> Application {
        match revision {
            Revision::Initial => self.0.application("one"),
            Revision::Updated => self.0.application("two").instance(InstanceType::Basic),
            Revision::Replaced => {
                let moved = self.0.made("two", ("other", "Echo"), digest("two"));
                moved.instance(InstanceType::Basic)
            }
        }
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let account = self.0.lock();
        let found = &account.containers.applications;
        let Some(revision) = expected else {
            assert!(found.is_empty(), "{found:?}");
            assert!(
                account
                    .containers
                    .registry
                    .tags
                    .values()
                    .all(BTreeMap::is_empty)
            );
            return Ok(());
        };
        let [found] = found.as_slice() else {
            panic!("expected one application, found {found:?}");
        };
        let (says, memory, namespace) = match revision {
            Revision::Initial => ("one", 256, "n1"),
            Revision::Updated => ("two", 1024, "n1"),
            Revision::Replaced => ("two", 1024, "n2"),
        };
        let image = found["configuration"]["image"].as_str().unwrap();
        assert!(image.ends_with(&digest(says)), "{image}");
        assert_eq!(found["configuration"]["memory_mib"], memory);
        assert_eq!(found["durable_objects"]["namespace_id"], namespace);
        assert_eq!(found["max_instances"], 20);
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        let image = format!(
            "registry.cloudflare.com/{ACCOUNT}/theirs@sha256:{}",
            "0".repeat(64)
        );
        self.0.lock().containers.applications[0]["configuration"]["image"] = json!(image);
        Ok(())
    }

    async fn remove(&self, _: Revision) -> Result<()> {
        assert_eq!(self.0.lock().containers.applications.len(), 1);
        self.0.lock().containers.applications.clear();
        self.0.lock().containers.registry.tags.clear();
        Ok(())
    }
}

#[tokio::test]
async fn container_applications_conform() -> Result<()> {
    let (_server, live) = Live::new().await;
    check_provider(Fixture(live)).await
}

#[tokio::test]
async fn approvals_of_container_applications_conform() -> Result<()> {
    let (_server, live) = Live::new().await;
    check_approvals(Fixture(live)).await
}

#[tokio::test]
async fn a_new_image_rolls_out_and_the_one_before_it_is_kept() {
    let (_server, live) = Live::new().await;
    let options = Options::stage("prod");
    live.lock().containers.running = 3;
    live.deploy("one").await.unwrap();
    let made = live.runs();
    assert_eq!(
        (&made["instances"], &made["max_instances"]),
        (&json!(0), &json!(3))
    );
    live.deploy("two").await.unwrap();
    assert_eq!(live.kept(), sorted(&["one", "two"]));

    let (repository, _) = live.images().pop_first().unwrap();
    let theirs = ("latest".to_owned(), format!("sha256:{}", "a".repeat(64)));
    {
        let mut account = live.lock();
        let tags = account
            .containers
            .registry
            .tags
            .get_mut(&repository)
            .unwrap();
        tags.insert(theirs.0.clone(), theirs.1.clone());
    }

    let plan = live.running("three").plan(&options).await.unwrap();
    assert_eq!(plan.change("Echo").unwrap().action, Action::Update);
    let text = plan.render(false);
    for line in [
        "rolls out to its running containers, a part of them first: each stops, then starts again with an empty disk",
        "deletes 1 old image once the rollout is through",
    ] {
        assert!(text.contains(line), "{text}");
    }
    for word in ["latest", "internet", "permissions"] {
        assert!(!text.contains(word), "{text}");
    }
    live.deploy("three").await.unwrap();
    let mut kept = sorted(&["two", "three"]);
    kept.push(theirs.1);
    kept.sort();
    assert_eq!(live.kept(), kept);

    let steps: Vec<_> = live
        .lock()
        .containers
        .rollouts
        .iter()
        .map(percentages)
        .collect();
    assert_eq!(steps, [[34, 100], [34, 100]]);
    live.lock().containers.running = 0;
    let idle = live.running("four").plan(&options).await.unwrap();
    let text = idle.render(false);
    assert!(
        text.contains("rolls out in one step, since no container runs"),
        "{text}"
    );
    live.deploy("four").await.unwrap();
    assert_eq!(percentages(&live.lock().containers.rollouts[2]), [100]);
    let again = live.running("four").plan(&options).await.unwrap();
    assert_eq!(again.change("Echo").unwrap().action, Action::Noop);
}

#[tokio::test]
async fn an_unfinished_rollout_deletes_no_image_and_a_later_deploy_does() {
    let (_server, live) = Live::new().await;
    live.deploy("one").await.unwrap();
    live.deploy("two").await.unwrap();
    live.lock().containers.reads = None;
    live.deploy("three").await.unwrap();
    assert!(
        live.runs()["configuration"]["image"]
            .as_str()
            .unwrap()
            .ends_with(&digest("two"))
    );
    assert_eq!(live.kept(), sorted(&["one", "two", "three"]));

    live.lock().containers.reads = Some(0);
    live.lock().containers.hides_images = true;
    live.deploy("four").await.unwrap();
    assert_eq!(live.kept(), sorted(&["one", "two", "three", "four"]));

    live.lock().containers.hides_images = false;
    live.deploy("five").await.unwrap();
    assert_eq!(live.kept(), sorted(&["four", "five"]));
}

#[derive(Default)]
struct Heard(Mutex<Vec<String>>);

impl spelter::Reporter for Heard {
    fn event(&self, event: spelter::Event<'_>) {
        if let spelter::Event::Waiting { reason, .. } = event {
            self.0.lock().unwrap().push(reason.to_owned());
        }
    }
}

#[tokio::test]
async fn a_deploy_says_where_the_rollout_stands_once_for_each_change() {
    let (_server, live) = Live::new().await;
    live.lock().containers.running = 3;
    live.deploy("one").await.unwrap();
    live.lock().containers.reads = Some(3);
    let (heard, options) = (Heard::default(), Options::stage("prod"));
    let app = live.running("two");
    app.deploy_with(&options, &heard, &spelter::ApproveAll)
        .await
        .unwrap();
    let said = "the rollout is at step 1 of 2, 0 of 3 containers replaced";
    assert_eq!(*heard.0.lock().unwrap(), [said]);
}

#[tokio::test]
async fn a_reverted_rollout_fails_the_deploy_in_cloudflares_words() {
    let (_server, live) = Live::new().await;
    live.deploy("one").await.unwrap();
    live.lock().containers.ends = Some(("reverted", "containers did not become healthy"));
    let error = live.deploy("two").await.unwrap_err().to_string();
    assert!(
        error.contains("was reverted: containers did not become healthy"),
        "{error}"
    );
    assert_eq!(live.kept(), sorted(&["one", "two"]));
    live.deploy("two").await.unwrap();
    assert!(
        live.runs()["configuration"]["image"]
            .as_str()
            .unwrap()
            .ends_with(&digest("two"))
    );
}

#[tokio::test]
async fn a_deploy_never_takes_an_earlier_rollout_for_its_own() {
    let (_server, live) = Live::new().await;
    let options = Options::stage("prod");
    let cloud = live.cloud();
    let app = |says: &'static str| {
        let (live, cloud) = (live.clone(), cloud.clone());
        let app = Stack::new("shop").provide(cloud).state(live.state.clone());
        app.program(move |cx| {
            cx.add(live.application(says));
            async { Ok(()) }
        })
    };
    app("one").deploy(&options).await.unwrap();
    let id = live.runs()["id"].as_str().unwrap().to_owned();
    live.lock().containers.reads = Some(3);
    live.lock().fail_once = Some(format!("GET containers/applications/{id}/rollouts/"));
    app("two").deploy(&options).await.unwrap_err();
    app("three").deploy(&options).await.unwrap();
    let runs = live.runs();
    let image = runs["configuration"]["image"].as_str().unwrap();
    assert!(image.ends_with(&digest("three")), "{image}");
    live.lock().containers.ends = Some(("reverted", "unhealthy"));
    app("four").deploy(&options).await.unwrap_err();
    app("four").deploy(&options).await.unwrap();
    let runs = live.runs();
    let image = runs["configuration"]["image"].as_str().unwrap();
    assert!(image.ends_with(&digest("four")), "{image}");
}

#[tokio::test]
async fn opening_or_closing_the_internet_restarts_the_containers_even_after_a_stop() {
    let (_server, live) = Live::new().await;
    live.lock().containers.running = 1;
    let options = Options::stage("prod");
    let app = |open: bool| {
        let own = live.clone();
        live.app(move || own.application("one").internet(open))
    };
    let rollouts = || live.lock().containers.rollouts.len();
    app(false).deploy(&options).await.unwrap();
    let text = app(true).plan(&options).await.unwrap().to_string();
    assert!(
        text.contains("rolls out to its running containers"),
        "{text}"
    );
    live.lock().fail_once = Some("POST containers/applications/".into());
    app(true).deploy(&options).await.unwrap_err();
    assert_eq!(rollouts(), 0);
    live.lock().containers.ends = Some(("reverted", "unhealthy"));
    app(true).deploy(&options).await.unwrap_err();
    app(true).deploy(&options).await.unwrap();
    assert_eq!(rollouts(), 2);
    assert!(app(true).plan(&options).await.unwrap().is_noop());
    app(false).deploy(&options).await.unwrap();
    assert_eq!(rollouts(), 3);
    assert_eq!(live.kept(), [digest("one")]);
}

#[tokio::test]
async fn a_restart_given_up_after_the_deploy_is_drift_and_a_stopped_deploy_goes_on_with_its_own() {
    let (_server, live) = Live::new().await;
    live.lock().containers.running = 1;
    let options = Options::stage("prod");
    let app = |open: bool| {
        let own = live.clone();
        live.app(move || own.application("one").internet(open))
    };
    let rollouts = || live.lock().containers.rollouts.len();
    app(true).deploy(&options).await.unwrap();
    live.lock().containers.reads = None;
    app(false).deploy(&options).await.unwrap();
    assert_eq!(app(false).drift(&options).await.unwrap().exit_code(), 0);
    live.lock().containers.rollouts[0]["status"] = json!("reverted");
    let drift = app(false).drift(&options).await.unwrap();
    assert_eq!(drift.resources["Echo"], Drift::Changed);
    live.lock().containers.reads = Some(0);
    app(false).repair(&options).await.unwrap();
    assert_eq!(rollouts(), 2);
    assert_eq!(app(false).drift(&options).await.unwrap().exit_code(), 0);

    let id = live.runs()["id"].as_str().unwrap().to_owned();
    live.lock().fail_once = Some(format!("GET containers/applications/{id}/rollouts/"));
    app(true).deploy(&options).await.unwrap_err();
    app(true).deploy(&options).await.unwrap();
    assert_eq!(rollouts(), 3);
    assert_eq!(app(true).drift(&options).await.unwrap().exit_code(), 0);
}

#[tokio::test]
async fn a_new_size_rolls_out_and_keeps_the_image_before_too() {
    let (_server, live) = Live::new().await;
    let options = Options::stage("prod");
    let sized = |instance: InstanceType| {
        let own = live.clone();
        live.app(move || own.application("two").instance(instance))
    };
    live.deploy("one").await.unwrap();
    live.deploy("two").await.unwrap();
    for (instance, memory) in [(InstanceType::Basic, 1024), (InstanceType::Lite, 256)] {
        let text = sized(instance).plan(&options).await.unwrap().to_string();
        assert!(
            text.contains("rolls out") && !text.contains("old image"),
            "{text}"
        );
        sized(instance).deploy(&options).await.unwrap();
        assert_eq!(live.runs()["configuration"]["memory_mib"], memory);
        assert_eq!(live.kept(), sorted(&["one", "two"]));
    }
    live.deploy("three").await.unwrap();
    assert_eq!(live.kept(), sorted(&["two", "three"]));
}

#[tokio::test]
async fn a_change_by_hand_is_drift_and_repair_puts_it_back() {
    let (_server, live) = Live::new().await;
    let options = Options::stage("prod");
    live.deploy("one").await.unwrap();
    let made = live.runs();
    type Change = fn(&mut Account);
    let changes: [Change; 3] = [
        |account| account.containers.applications[0]["max_instances"] = json!(99),
        |account| account.containers.applications[0]["configuration"]["memory_mib"] = json!(1024),
        |account| {
            let namespace = account.namespaces.remove("n1").unwrap();
            account.namespaces.insert("n3".into(), namespace);
        },
    ];
    for (number, change) in changes.into_iter().enumerate() {
        let app = live.running("one");
        assert_eq!(app.drift(&options).await.unwrap().exit_code(), 0);
        change(&mut live.lock());
        let drift = app.drift(&options).await.unwrap();
        assert_eq!(drift.resources["Echo"], Drift::Changed, "{number}");
        app.repair(&options).await.unwrap();
        let runs = live.runs();
        for field in ["max_instances", "configuration", "name"] {
            assert_eq!(runs[field], made[field], "{number}");
        }
    }
    assert_eq!(live.lock().containers.applications.len(), 1);
    assert_eq!(live.runs()["durable_objects"]["namespace_id"], "n3");
    assert_eq!(live.kept(), [digest("one")]);
}

#[tokio::test]
async fn a_removal_deletes_the_application_before_its_images_and_finishes_after_a_stop() {
    let (_server, live) = Live::new().await;
    let options = Options::stage("prod");
    live.deploy("one").await.unwrap();
    live.deploy("two").await.unwrap();
    live.lock().writes.clear();
    live.lock().fail_once = Some("POST containers/registries".into());
    let removed = live.running("two").destroy(&options).await;
    assert!(removed.is_err());
    assert!(live.lock().containers.applications.is_empty());
    assert_eq!(live.kept().len(), 2);
    live.running("two").destroy(&options).await.unwrap();
    assert!(live.kept().is_empty());
    let writes = live.lock().writes.clone();
    let first = |what: &str| {
        writes
            .iter()
            .position(|write| write.contains(what))
            .unwrap()
    };
    assert!(
        first("DELETE containers/applications") < first("DELETE /v2/"),
        "{writes:?}"
    );
}

#[tokio::test]
async fn two_stages_never_see_each_others_images() {
    let (_server, live) = Live::new().await;
    live.deploy("one").await.unwrap();
    let (other, says) = (live.clone(), "one");
    let staging = live.app(move || other.made(says, ("other", "Echo"), digest(says)));
    staging.deploy(&Options::stage("staging")).await.unwrap();
    let repositories: Vec<_> = live.images().into_keys().collect();
    let [prod, staging_repository] = repositories.as_slice() else {
        panic!("{repositories:?}");
    };
    assert!(prod.contains("shop-echo-prod-"), "{prod}");
    assert!(staging_repository.contains("shop-echo-staging-"));
    staging.destroy(&Options::stage("staging")).await.unwrap();
    assert_eq!(live.kept(), sorted(&["one"]));
}

#[tokio::test]
async fn what_cannot_run_is_refused_in_words() {
    let (_server, live) = Live::new().await;
    let options = Options::stage("prod");
    let refused = async |declare: Box<dyn Fn() -> Application + Send + Sync>| {
        let app = live.app(declare);
        match app.plan(&options).await {
            Err(error) => error.to_string(),
            Ok(_) => app
                .deploy(&options)
                .await
                .map(drop)
                .unwrap_err()
                .to_string(),
        }
    };
    let one = live.application("one");
    let none = one.clone().max_instances(0u32);
    let error = refused(Box::new(move || none.clone())).await;
    assert!(
        error.contains("runs at most 0 containers; give it at least 1"),
        "{error}"
    );
    let swapped = live.made("one", ("web", "Echo"), digest("two"));
    let error = refused(Box::new(move || swapped.clone())).await;
    assert!(
        error.contains("not the one its executable makes"),
        "{error}"
    );
    let missing = live.made("one", ("web", "Room"), digest("one"));
    let error = refused(Box::new(move || missing.clone())).await;
    assert!(
        error.contains("the Worker web has no Durable Object class Room"),
        "{error}"
    );

    live.lock().containers.applications.push(json!({
        "id": "theirs", "name": "by-hand", "max_instances": 1,
        "configuration": {"image": "docker.io/library/alpine@sha256:0"},
        "durable_objects": {"namespace_id": "n1"},
    }));
    let theirs = one.clone();
    let error = refused(Box::new(move || theirs.clone())).await;
    assert!(
        error.contains(
            "already has the container application by-hand, which this stack did not create"
        ),
        "{error}"
    );
    live.lock().containers.applications.clear();
    live.lock().namespaces.get_mut("n1").unwrap().use_containers = false;
    let error = refused(Box::new(move || one.clone())).await;
    assert!(
        error.contains("DURABLE_OBJECT_NOT_CONTAINER_ENABLED"),
        "{error}"
    );
}

#[tokio::test]
async fn a_plan_says_when_containers_may_reach_the_internet() {
    let (_server, live) = Live::new().await;
    let options = Options::stage("prod");
    live.deploy("one").await.unwrap();
    let open = live.clone();
    let open = live.app(move || open.application("one").max_instances(3u32).internet(true));
    let says = "its containers may reach the internet";
    let text = open.plan(&options).await.unwrap().render(false);
    assert!(text.contains(says), "{text}");
    open.deploy(&options).await.unwrap();
    assert_eq!(live.lock().containers.rollouts.len(), 1);
    let text = open.plan(&options).await.unwrap().render(false);
    assert!(!text.contains(says), "{text}");
}

struct Echo;

struct Loud;

macro_rules! contained {
    ($class:ident, $spec:expr) => {
        impl Object for $class {
            const CLASS: &'static str = stringify!($class);
            const CONTAINER: Option<Spec> = Some($spec);
            type Given = ();

            async fn start(_: State, _: &()) -> Result<Self> {
                Ok($class)
            }

            async fn fetch(&self, _: &(), _: Request) -> Result<Response> {
                Ok(Response::ok(""))
            }
        }
    };
}

contained!(Echo, Spec::new(Runs::rust("echo-server")).max_instances(3));
contained!(
    Loud,
    Spec::new(Runs::rust("echo-server"))
        .instance(InstanceType::Basic)
        .open_internet()
);

async fn page(_: &(), _: Request) -> Result<Response> {
    Ok(Response::ok(""))
}

async fn built<F: Future>(dir: &std::path::Path, run: F) -> F::Output {
    let module = dir.join("module");
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(module.join("index.js"), "export default {}").unwrap();
    let evidence = crate::build::evidence(&<() as Bindings<Worker>>::CONTRACT);
    std::fs::write(module.join("index_bg.wasm"), evidence).unwrap();
    std::fs::write(dir.join("echo-server"), executable("one")).unwrap();
    let module = Artifact::from_path(&module).unwrap();
    let run = crate::build::PREBUILT.scope(module, run);
    let run = PREBUILT.scope(dir.join("echo-server"), run);
    crate::local::ROOT.scope(dir.join("local"), run).await
}

#[tokio::test]
async fn a_hosted_class_brings_the_application_of_its_container() {
    let (server, account) = simulator::account().await;
    let (dir, state) = (tempfile::tempdir().unwrap(), MemoryState::new());
    let options = Options::stage("prod");
    let app = |class: Option<bool>| {
        let cloud = Cloudflare::mock(server.uri()).account(ACCOUNT);
        let app = Stack::new("shop").provide(cloud).state(state.clone());
        app.program(move |cx| async move {
            let web = Worker::new("Web").handler(page);
            match class {
                Some(false) => cx.add(web.hosts::<Echo>()),
                Some(true) => cx.add(web.hosts::<Loud>().class_renamed_from("Echo")),
                None => cx.add(web.destroy()),
            };
            Ok(())
        })
    };
    let plan = built(dir.path(), app(Some(false)).plan(&options)).await;
    let text = plan.unwrap().to_string();
    for said in [
        "+ WebEchoContainer",
        "max_instances: 3",
        r#"containers: ["Echo"]"#,
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    built(dir.path(), app(Some(false)).deploy(&options))
        .await
        .unwrap();
    let (namespace, first) = {
        let account = account.lock().unwrap();
        let script = account.scripts.values().next().unwrap();
        assert_eq!(
            script.metadata["containers"],
            json!([{"class_name": "Echo"}])
        );
        let namespace = account.namespaces.keys().next().unwrap().clone();
        (namespace, account.containers.applications[0].clone())
    };
    assert_eq!(first["durable_objects"]["namespace_id"], json!(namespace));
    let image = first["configuration"]["image"].as_str().unwrap();
    assert!(image.ends_with(&digest("one")), "{image}");
    let plan = built(dir.path(), app(Some(false)).plan(&options)).await;
    assert!(plan.unwrap().is_noop());

    let plan = built(dir.path(), app(Some(true)).plan(&options)).await;
    let text = plan.unwrap().to_string();
    assert!(
        text.contains("its containers may reach the internet"),
        "{text}"
    );
    let online = |account: &Account| {
        let script = account.scripts.values().next().unwrap();
        let mut bindings = script.metadata["bindings"].as_array().unwrap().iter();
        let online = bindings.find(|binding| binding["name"] == "SPELTER_ONLINE");
        online.map(|online| online["text"].clone())
    };
    assert_eq!(online(&account.lock().unwrap()), None);
    built(dir.path(), app(Some(true)).deploy(&options))
        .await
        .unwrap();
    {
        let account = account.lock().unwrap();
        assert_eq!(online(&account), Some(json!(r#"["Loud"]"#)));
        let [renamed] = account.containers.applications.as_slice() else {
            panic!("{:?}", account.containers.applications);
        };
        assert_eq!(renamed["id"], first["id"]);
        assert_eq!(renamed["max_instances"], 20);
    }

    {
        let mut account = account.lock().unwrap();
        account.scripts.clear();
        account.namespaces.clear();
    }
    let mut force = Options::stage("prod");
    force.force = true;
    let plan = built(dir.path(), app(Some(true)).plan(&force)).await;
    let text = plan.unwrap().to_string();
    assert!(text.contains("is made again for its class"), "{text}");
    built(dir.path(), app(Some(true)).deploy(&force))
        .await
        .unwrap();
    {
        let account = account.lock().unwrap();
        let [again] = account.containers.applications.as_slice() else {
            panic!("{:?}", account.containers.applications);
        };
        let namespace = account.namespaces.keys().next().unwrap();
        assert_eq!(again["durable_objects"]["namespace_id"], json!(namespace));
        assert_ne!(again["id"], first["id"]);
    }

    built(dir.path(), app(None).deploy(&options)).await.unwrap();
    let account = account.lock().unwrap();
    assert!(account.containers.applications.is_empty() && account.namespaces.is_empty());
}

#[tokio::test]
async fn a_local_worker_is_given_the_image_of_its_class() {
    let dir = tempfile::tempdir().unwrap();
    let store = spelter::LocalState::new(dir.path().join("state"));
    let deploy = |date: &'static str| {
        let store = &store;
        let app = Stack::new("shop").program(move |cx| async move {
            let web = Worker::new("Web").handler(page).hosts::<Echo>();
            cx.add(web.compatibility_date(date));
            Ok(())
        });
        let local = async move { app.deploy_dev("dev", Cloudflare::local(), store).await };
        async {
            let local = crate::build::LOCAL.scope(true, local);
            let deployed = built(dir.path(), local).await.unwrap();
            let workers = deployed.resources_of::<Worker<()>>().unwrap();
            let config = std::fs::read(workers["Web"].config.as_ref().unwrap()).unwrap();
            serde_json::from_slice::<Value>(&config).unwrap()
        }
    };
    let config = deploy("2026-10-01").await;
    let [container] = config["containers"].as_array().unwrap().as_slice() else {
        panic!("{config}");
    };
    assert_eq!(container["class_name"], "Echo");
    let dockerfile = std::path::Path::new(container["image"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(dockerfile).unwrap(),
        "FROM scratch\nADD layer.tar /\nUSER 65532:65532\nWORKDIR /\nCMD [\"/app\"]\n"
    );
    assert!(dockerfile.with_file_name("layer.tar").is_file());
    let changed = deploy("2026-10-02").await;
    assert_eq!(changed["compatibility_date"], "2026-10-02");
    assert_eq!(changed["containers"], config["containers"]);
}

#[tokio::test]
async fn an_image_of_another_registry_is_run_and_not_pushed() {
    const NGINX: &str = "docker.io/library/nginx@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const _: Runs = Runs::registry(NGINX);
    let (_server, live) = Live::new().await;
    live.deploy("one").await.unwrap();
    let app = live.app(|| Application::new("Echo", "web", "Echo", NGINX));
    let options = Options::stage("prod");
    let text = app.plan(&options).await.unwrap().to_string();
    assert!(text.contains(NGINX), "{text}");
    app.deploy(&options).await.unwrap();
    assert_eq!(live.runs()["configuration"]["image"], NGINX);
    assert_eq!(live.kept(), [digest("one")]);
    assert!(app.plan(&options).await.unwrap().is_noop());
    for loose in [
        "nginx@sha256:",
        "docker.io/library/nginx:1",
        &NGINX[10..],
        &NGINX[..90],
    ] {
        let refused = std::panic::catch_unwind(|| Runs::registry(loose.to_owned().leak()));
        assert!(refused.is_err(), "{loose}");
    }
}
