use std::sync::{Arc, Mutex};

use spelter::prelude::*;
use spelter::{Action, App, Grant, MemoryState, Options, Plan, interpolate};

use super::Cloudflare;
use super::simulator::{self, ACCOUNT, Account};
use crate::binding::Allow;
use crate::identity;
use crate::worker::{Env, Request, Response, Worker};

pub struct Assume;

impl Bindings<Worker> for Assume {
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Worker, String>> {
        let id = identity::of(cx)?.id.clone();
        let role = interpolate!("arn:aws:iam::123456789012:role/{}", id);
        let field = |text: &str| Input::from(text.to_owned()).erase();
        let binding = [
            ("provider", field("aws")),
            ("role_arn", Input::from(role).erase()),
            ("region", field("eu-north-1")),
        ];
        Ok(
            Grant::new("Test.Assume", "AWS".to_owned()).allow(Allow::binding(
                "AWS",
                "federated_credential",
                binding,
            )),
        )
    }

    async fn connect(_: String, _: &Env) -> Result<Self> {
        Ok(Assume)
    }
}

#[allow(dead_code)]
#[derive(Bindings)]
struct Trusted {
    aws: Assume,
}

async fn plain(_: &(), _: Request) -> Result<Response> {
    Ok(Response::ok(""))
}

async fn trusted(_: &Trusted, _: Request) -> Result<Response> {
    Ok(Response::ok(""))
}

#[derive(Clone, Copy, PartialEq)]
enum Program {
    Empty,
    Plain,
    Trusted,
    Two,
}

struct Project {
    server: wiremock::MockServer,
    account: Arc<Mutex<Account>>,
    state: MemoryState,
}

impl Project {
    async fn new() -> Self {
        let (server, account) = simulator::account().await;
        Project {
            server,
            account,
            state: MemoryState::new(),
        }
    }

    fn app(&self, program: Program) -> App {
        Stack::new("shop")
            .provide(Cloudflare::mock(self.server.uri()).account(ACCOUNT))
            .state(self.state.clone())
            .program(move |cx| async move {
                match program {
                    Program::Empty => {}
                    Program::Plain => drop(cx.add(Worker::new("Api").handler(plain))),
                    Program::Trusted => drop(cx.add(Worker::new("Api").handler(trusted))),
                    Program::Two => {
                        cx.add(Worker::new("Api").handler(trusted));
                        cx.scope("shop").add(Worker::new("Api").handler(trusted));
                    }
                }
                Ok(outputs! {})
            })
    }

    async fn plan(&self, program: Program) -> Result<Plan> {
        built(self.app(program).plan(&prod())).await
    }

    async fn deploy(&self, program: Program) -> Result<()> {
        built(self.app(program).deploy(&prod())).await.map(drop)
    }

    fn account(&self) -> std::sync::MutexGuard<'_, Account> {
        self.account.lock().unwrap()
    }

    fn worker(&self) -> (String, String, Option<String>) {
        let account = self.account();
        let [(name, script)] = Vec::from_iter(&account.scripts)[..] else {
            panic!("expected one Worker, found {:?}", account.scripts.keys());
        };
        let bindings = script.metadata["bindings"].as_array().into_iter().flatten();
        let mut roles = bindings.filter_map(|binding| binding["role_arn"].as_str());
        let role = roles
            .next()
            .map(|arn| arn.rsplit('/').next().unwrap().to_owned());
        (name.clone(), script.id.clone(), role)
    }
}

fn prod() -> Options {
    Options::stage("prod")
}

async fn built<T>(future: impl Future<Output = T>) -> T {
    simulator::prebuilt::<Trusted, T>(future).await
}

#[tokio::test]
async fn a_new_worker_has_its_id_before_its_code() {
    let project = Project::new().await;
    let plan = project.plan(Program::Trusted).await.unwrap();
    let said = plan.render(false);
    assert!(said.contains("Makes Api without code first"), "{said}");
    assert!(project.account().writes.is_empty());
    project.deploy(Program::Trusted).await.unwrap();
    let (name, id, role) = project.worker();
    assert_eq!(role.as_ref(), Some(&id));
    let writes = project.account().writes.clone();
    assert_eq!(writes[0], "POST workers/workers");
    assert_eq!(writes[1], format!("PUT workers/scripts/{name}"));
    let again = project.plan(Program::Trusted).await.unwrap();
    assert!(again.is_noop(), "{}", again.render(false));
}

#[tokio::test]
async fn each_worker_finds_its_own_identity_in_its_scope() {
    let project = Project::new().await;
    project.deploy(Program::Two).await.unwrap();
    let left = project.app(Program::Two).resources(&prod()).await.unwrap();
    let ids = Vec::from_iter(left.iter().map(|resource| resource.id()));
    assert_eq!(ids, ["Api", "ApiIdentity", "shop/Api", "shop/ApiIdentity"]);
    let account = project.account();
    assert_eq!(account.scripts.len(), 2);
    for (name, script) in &account.scripts {
        let binding = &script.metadata["bindings"];
        let role = binding.as_array().into_iter().flatten();
        let role = Vec::from_iter(role.filter_map(|binding| binding["role_arn"].as_str()));
        let own = format!("arn:aws:iam::123456789012:role/{}", script.id);
        assert_eq!(role, [own], "{name}");
    }
}

#[tokio::test]
async fn a_worker_that_is_there_keeps_its_name_and_id_when_it_gets_and_loses_an_identity() {
    let project = Project::new().await;
    project.deploy(Program::Plain).await.unwrap();
    let (name, id, _) = project.worker();
    let plan = project.plan(Program::Trusted).await.unwrap();
    let said = plan.render(false);
    assert_eq!(plan.change("Api").unwrap().action, Action::Update);
    assert!(
        said.contains("Api is there already. This only reads its ID."),
        "{said}"
    );
    project.account().writes.clear();
    project.deploy(Program::Trusted).await.unwrap();
    assert_eq!(
        project.worker(),
        (name.clone(), id.clone(), Some(id.clone()))
    );
    let made = |write: &String| write == "POST workers/workers";
    assert!(!project.account().writes.iter().any(made));

    project.deploy(Program::Plain).await.unwrap();
    assert_eq!(project.worker(), (name, id, None));
    assert!(project.plan(Program::Plain).await.unwrap().is_noop());
}

#[tokio::test]
async fn a_deploy_that_stops_before_the_upload_goes_on_or_is_destroyed_without_a_trace() {
    for next in [Program::Trusted, Program::Plain, Program::Empty] {
        let project = Project::new().await;
        project.account().refuse_uploads = true;
        project.deploy(Program::Trusted).await.unwrap_err();
        let (name, id, role) = project.worker();
        assert_eq!(role, None);
        project.account().refuse_uploads = false;
        project.deploy(next).await.unwrap();
        match next {
            Program::Empty => {
                assert!(project.account().scripts.is_empty());
                let left = project.app(next).resources(&prod()).await.unwrap();
                assert!(left.is_empty(), "{left:?}");
            }
            Program::Trusted => assert_eq!(project.worker(), (name, id.clone(), Some(id))),
            Program::Plain => assert_eq!(project.worker(), (name, id, None)),
            Program::Two => unreachable!(),
        }
        assert!(project.plan(next).await.unwrap().is_noop());
    }
}

#[tokio::test]
async fn a_worker_made_again_has_a_new_id_and_what_trusts_it_follows() {
    let project = Project::new().await;
    project.deploy(Program::Trusted).await.unwrap();
    let (name, id, _) = project.worker();
    project.account().scripts.clear();
    let refresh = Options {
        force: true,
        ..prod()
    };
    built(project.app(Program::Trusted).deploy(&refresh))
        .await
        .unwrap();
    let (again, new, role) = project.worker();
    assert_eq!(again, name);
    assert_ne!(new, id);
    assert_eq!(role, Some(new));
    assert!(project.plan(Program::Trusted).await.unwrap().is_noop());
}

#[tokio::test]
async fn a_worker_of_someone_else_under_the_name_is_left_alone() {
    let project = Project::new().await;
    project.account().refuse_uploads = true;
    project.deploy(Program::Trusted).await.unwrap_err();
    let (name, ..) = project.worker();
    let theirs = simulator::Script {
        id: "f".repeat(32),
        ..Default::default()
    };
    project.account().scripts.insert(name, theirs);
    project.account().refuse_uploads = false;
    let refused = project
        .deploy(Program::Trusted)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("it already exists and is held by the owner of Worker"),
        "{refused}"
    );
    assert_eq!(project.worker().1, "f".repeat(32));
}

#[tokio::test]
async fn local_development_says_that_only_a_deployed_worker_has_an_identity() {
    let project = Project::new().await;
    let scratch = tempfile::tempdir().unwrap();
    let app = project.app(Program::Trusted);
    let deploy = app.deploy_dev("dev", Cloudflare::local(), &project.state);
    let deploy = crate::local::ROOT.scope(scratch.path().to_path_buf(), built(deploy));
    let refused = deploy.await.map(drop).unwrap_err().to_string();
    assert!(refused.contains("the field `aws` (Test.Assume) reaches aws as this Worker, and Cloudflare signs that only for a deployed Worker"), "{refused}");
}

#[tokio::test]
async fn a_first_deploy_that_needs_the_id_is_not_saved() {
    let project = Project::new().await;
    let refused = built(project.app(Program::Trusted).save_plan(&prod())).await;
    let refused = refused.map(drop).unwrap_err().to_string();
    assert!(
        refused.contains("Api needs ApiIdentity.id, which is known only after a deploy"),
        "{refused}"
    );
    project.deploy(Program::Trusted).await.unwrap();
    built(project.app(Program::Trusted).save_plan(&prod()))
        .await
        .unwrap();
}

type Note = crate::kv::Namespace;

struct Noted<const N: usize>;

impl<const N: usize> Bindings<Worker> for Noted<N> {
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Worker, String>> {
        let first = cx.reference::<Note>("First");
        let second = cx.reference::<Note>("Second");
        let note = identity::beside(cx, "Note", |id| match N {
            0 => Note::new(id).title(&first.title),
            1 => Note::new(id).title(&second.title),
            2 => Note::new(id).title(interpolate!("{}-{}", first.title, second.title)),
            3 => Note::new(id).title(interpolate!("{}-{}", second.title, first.title)),
            4 => Note::new(id).title(&first.title).retain(),
            _ => Note::new(id).title(first.title.map(|title| title)),
        })?;
        Ok(Grant::new("Test.Noted", note.id().to_owned()))
    }

    async fn connect(_: String, _: &Env) -> Result<Self> {
        Ok(Noted)
    }
}

#[allow(dead_code)]
#[derive(Bindings)]
struct Notes {
    a: Noted<0>,
    again: Noted<0>,
    b: Noted<1>,
    c: Noted<2>,
    c_again: Noted<2>,
    d: Noted<3>,
    e: Noted<4>,
    f: Noted<5>,
    f_again: Noted<5>,
}

#[tokio::test]
async fn companions_of_one_name_are_shared_only_when_the_same_was_declared() {
    async fn noted(_: &Notes, _: Request) -> Result<Response> {
        Ok(Response::ok(""))
    }
    let project = Project::new().await;
    let app = Stack::new("shop")
        .provide(Cloudflare::mock(project.server.uri()).account(ACCOUNT))
        .program(|cx| async move {
            cx.add(Note::new("First"));
            cx.add(Note::new("Second"));
            cx.add(Worker::new("Api").handler(noted));
            Ok(())
        });
    let document = simulator::prebuilt::<Notes, _>(app.document(&prod())).await;
    let document = document.unwrap();
    let api = document.resources.iter().find(|r| r.id == "Api").unwrap();
    let given = |field: &str| api.inputs.given[field].wiring.as_str().unwrap().to_owned();
    assert_eq!(given("a"), "ApiNote");
    assert_eq!(given("again"), "ApiNote");
    let fields = ["a", "b", "c", "d", "e", "f", "f_again"];
    let mut ids = Vec::from(fields.map(given));
    assert_eq!(given("c"), given("c_again"));
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), fields.len(), "{ids:?}");
    let declared = |id: &String| document.resources.iter().any(|r| r.id == *id);
    assert!(ids.iter().all(declared));

    let running = Scope::detached("shop", "prod");
    let running = Worker::from(Worker::new("Api").handler(noted)).given(&running);
    let wired = running.unwrap().plain_wiring().unwrap();
    assert_eq!(wired.len(), api.inputs.given.len());
    for (field, wiring) in &wired {
        assert_eq!(wiring.as_str().unwrap(), given(field), "{field}");
    }
}
