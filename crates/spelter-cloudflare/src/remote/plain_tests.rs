use serde_json::Value;
use spelter::{Action, Declare, MemoryState, Options, Stack};

use super::Cloudflare;
use super::plain::Plain;
use super::simulator::{self, ACCOUNT, Account, Deletion};

type Shared = std::sync::Arc<std::sync::Mutex<Account>>;

const STORE: &str = "5ec0e75000000000000000000000000a";

/// Under the parent [`STORE`].
fn collection<K: Plain>() -> String {
    let parents: serde_json::Map<String, Value> = super::plain::holes_in(K::PATH)
        .map(|hole| (hole.to_owned(), STORE.into()))
        .collect();
    super::plain::fill(K::PATH, &parents.into()).unwrap()
}

/// With [`STORE`] made, as every parent a kind's path names.
async fn with_parents<K: Plain>() -> (wiremock::MockServer, Shared) {
    let (server, account) = simulator::account().await;
    let parents: Vec<String> = super::plain::holes_in(K::PATH)
        .map(|hole| K::PATH[..K::PATH.find(&format!("/{{{hole}}}")).unwrap()].to_owned())
        .collect();
    for parent in parents {
        let made = serde_json::json!({"id": STORE, "name": "default_secrets_store"});
        account
            .lock()
            .unwrap()
            .plain
            .entry(parent)
            .or_default()
            .push(made);
    }
    (server, account)
}

fn objects<K: Plain>(account: &Shared) -> Vec<Value> {
    let account = account.lock().unwrap();
    account
        .plain
        .get(&collection::<K>())
        .cloned()
        .unwrap_or_default()
}

/// Every plain kind's lifecycle on the simulator: a create whose reply is
/// lost, a plan with no changes, a replacement, a hand-named object found
/// with and without `--adopt` and then, for a kind with a field that
/// replaces it, replaced under that name, a refused delete and one already
/// done.
pub(super) async fn lifecycle<K, D>(
    id: &str,
    [initial, replaced, by_hand]: [fn() -> D; 3],
    name: &str,
    by_hand_replaced: Option<fn() -> D>,
) where
    K: Plain,
    D: Declare<Resource = K> + Send + Sync + 'static,
{
    let (server, account) = with_parents::<K>().await;
    let state = MemoryState::new();
    let app = |declare: fn() -> D| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(declare());
                Ok(())
            })
    };
    let options = Options::stage("prod");
    let action = async |declare, options: &Options| {
        let plan = app(declare).plan(options).await.unwrap();
        plan.change(id).map(|change| change.action)
    };

    assert_eq!(action(initial, &options).await, Some(Action::Create));
    account.lock().unwrap().lose_next_create = true;
    assert!(app(initial).deploy(&options).await.is_err());
    app(initial).deploy(&options).await.unwrap();
    let made = objects::<K>(&account);
    assert_eq!(made.len(), 1, "{made:?}");
    for field in K::WRITE_ONLY {
        assert!(
            made[0].get(*field).is_some_and(|v| !v.is_null()),
            "{field} was not sent"
        );
    }
    assert_eq!(action(initial, &options).await, Some(Action::Noop));
    let state = app(initial).export_state(&options).await.unwrap();
    let canary = spelter::testing::SECRET_CANARY;
    assert!(!serde_json::to_string(&state).unwrap().contains(canary));

    assert_eq!(action(replaced, &options).await, Some(Action::Replace));
    app(replaced).deploy(&options).await.unwrap();
    let now = objects::<K>(&account);
    assert!(now.len() == 1 && now[0][K::ID] != made[0][K::ID], "{now:?}");

    account.lock().unwrap().next_delete = Some(Deletion::Refused);
    assert!(app(replaced).destroy(&options).await.is_err());
    assert_eq!(objects::<K>(&account).len(), 1);
    account.lock().unwrap().next_delete = Some(Deletion::GoneAlready);
    app(replaced).destroy(&options).await.unwrap();
    assert!(objects::<K>(&account).is_empty());

    let mut theirs = made[0].clone();
    theirs["name"] = name.into();
    theirs[K::ID] = "theirs".into();
    account
        .lock()
        .unwrap()
        .plain
        .entry(collection::<K>())
        .or_default()
        .push(theirs);
    let refused = app(by_hand).plan(&options).await.unwrap_err().to_string();
    assert!(refused.contains("--adopt"), "{refused}");
    let adopting = Options {
        adopt: true,
        ..options.clone()
    };
    app(by_hand).deploy(&adopting).await.unwrap();
    let kept = objects::<K>(&account);
    assert!(kept.len() == 1 && kept[0][K::ID] == "theirs", "{kept:?}");
    let last = match by_hand_replaced {
        Some(declare) => {
            let plan = app(declare).plan(&options).await.unwrap();
            let change = plan.change(id).unwrap();
            let order = format!("{:?}", change.removals[0].disposition);
            assert_eq!(
                (change.action, order.as_str()),
                (Action::Replace, "BeforeReplacement")
            );
            app(declare).deploy(&options).await.unwrap();
            let now = objects::<K>(&account);
            assert!(
                now.len() == 1 && now[0]["name"] == name && now[0][K::ID] != "theirs",
                "{now:?}"
            );
            declare
        }
        None => by_hand,
    };
    app(last).destroy(&options).await.unwrap();
    assert!(objects::<K>(&account).is_empty());
}

/// The attrs local development gives the kind, as a JSON object.
pub(crate) async fn local<K, D>(declare: fn() -> D) -> Value
where
    K: Plain,
    D: Declare<Resource = K> + Send + Sync + 'static,
{
    let dir = tempfile::tempdir().unwrap();
    let store = spelter::LocalState::new(dir.path().join("state"));
    let app = Stack::new("web").program(move |cx| async move {
        cx.add(declare());
        Ok(())
    });
    let deploy = app.deploy_dev("dev", Cloudflare::local(), &store);
    let deployment = crate::local::ROOT.scope(dir.path().to_path_buf(), deploy);
    let deployment = deployment.await.unwrap();
    let resources = deployment.resources_of::<K>().unwrap();
    serde_json::to_value(resources.into_values().next().unwrap()).unwrap()
}

#[tokio::test]
async fn a_secrets_store() {
    use crate::secrets_store::Store;
    lifecycle::<Store, Store>(
        "Keys",
        [
            || Store::new("Keys"),
            || Store::new("Keys").name("keys-renamed"),
            || Store::new("Keys").name("keys"),
        ],
        "keys",
        None,
    )
    .await;
    let local = local::<Store, Store>(|| Store::new("Keys")).await;
    assert!(
        local["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("web-keys-dev"))
    );
    assert!(
        local["id"].is_string() && local["account_id"].is_null(),
        "{local}"
    );
}

#[tokio::test]
async fn a_turnstile_widget() {
    use crate::turnstile::{Mode, Region, Widget};
    lifecycle::<Widget, Widget>(
        "Signup",
        [
            || Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed),
            || {
                Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed)
                    .region(Region::China)
            },
            || {
                Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed)
                    .name("signup")
            },
        ],
        "signup",
        Some(|| {
            Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed)
                .name("signup")
                .region(Region::China)
        }),
    )
    .await;
    let local = local::<Widget, Widget>(|| {
        Widget::new("Signup", vec!["localhost".to_owned()], Mode::Managed)
    })
    .await;
    assert_eq!(local["sitekey"], "1x00000000000000000000AA");
    assert!(local.get("secret").is_none(), "{local}");
}

#[tokio::test]
async fn a_turnstile_widget_changes_in_place_and_shows_drift() {
    use crate::turnstile::{Mode, Widget};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |mode: Mode| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(Widget::new(
                    "Signup",
                    vec!["app.example.com".to_owned()],
                    mode,
                ));
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(Mode::Managed).deploy(&options).await.unwrap();
    let plan = app(Mode::Invisible).plan(&options).await.unwrap();
    assert_eq!(plan.change("Signup").unwrap().action, Action::Update);
    app(Mode::Invisible).deploy(&options).await.unwrap();
    let widgets = objects::<Widget>(&account);
    assert_eq!(
        (widgets.len(), &widgets[0]["mode"]),
        (1, &"invisible".into())
    );
    assert!(
        account
            .lock()
            .unwrap()
            .writes
            .iter()
            .any(|w| w.starts_with("PUT challenges/widgets/"))
    );
    let plan = app(Mode::Invisible).plan(&options).await.unwrap();
    assert_eq!(plan.change("Signup").unwrap().action, Action::Noop);

    let edit = |mode: &str| {
        let mut account = account.lock().unwrap();
        account.plain.get_mut("challenges/widgets").unwrap()[0]["mode"] = mode.into();
    };
    edit("non-interactive");
    let drift = app(Mode::Invisible).drift(&options).await.unwrap();
    assert_eq!(
        drift.resources.get("Signup"),
        Some(&spelter::Drift::Changed)
    );
    let forced = Options {
        force: true,
        ..options.clone()
    };
    app(Mode::Invisible).deploy(&forced).await.unwrap();
    assert_eq!(objects::<Widget>(&account)[0]["mode"], "invisible");
}

struct OtherKey;

impl spelter::SecretSource for OtherKey {
    const NAME: &'static str = "SPELTER_OTHER_KEY";

    fn read() -> spelter::Result<spelter::Secret<String>> {
        Ok(spelter::Secret::new("another key".to_owned()))
    }
}

#[tokio::test]
async fn an_mtls_certificate() {
    use crate::mtls::Certificate;
    use spelter::testing::Canary;
    lifecycle::<Certificate, Certificate>(
        "Origin",
        [
            || Certificate::new("Origin", "PEM-1").private_key(Canary),
            || Certificate::new("Origin", "PEM-2").private_key(Canary),
            || {
                Certificate::new("Origin", "PEM-1")
                    .private_key(Canary)
                    .name("origin")
            },
        ],
        "origin",
        Some(|| {
            Certificate::new("Origin", "PEM-2")
                .private_key(Canary)
                .name("origin")
        }),
    )
    .await;
}

#[tokio::test]
async fn an_mtls_certificate_named_by_hand_is_replaced_by_deleting_it_first() {
    use crate::mtls::Certificate;
    use spelter::testing::{Canary, SECRET_CANARY};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |pem: &'static str, key: bool| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let certificate = Certificate::new("Origin", pem).name("origin");
                cx.add(if key {
                    certificate.private_key(Canary)
                } else {
                    certificate.private_key(OtherKey)
                });
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app("PEM-1", true).deploy(&options).await.unwrap();
    let first = objects::<Certificate>(&account);
    assert_eq!(first[0]["private_key"], SECRET_CANARY);
    let plan = app("PEM-2", true).plan(&options).await.unwrap();
    assert_eq!(plan.change("Origin").unwrap().action, Action::Replace);
    app("PEM-2", true).deploy(&options).await.unwrap();
    let now = objects::<Certificate>(&account);
    assert!(now.len() == 1 && now[0]["certificates"] == "PEM-2" && now[0]["id"] != first[0]["id"]);
    let refused = app("PEM-2", false)
        .deploy(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("cannot be changed in place, and its private_key changed"),
        "{refused}"
    );
}

#[tokio::test]
async fn removing_a_key_cloudflare_never_shows_is_refused() {
    use crate::mtls::Certificate;
    use spelter::testing::{Canary, SECRET_CANARY};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |key: bool| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let certificate = Certificate::new("Origin", "PEM-1");
                cx.add(if key {
                    certificate.private_key(Canary)
                } else {
                    certificate
                });
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(true).deploy(&options).await.unwrap();
    let writes = account.lock().unwrap().writes.len();
    let refused = app(false).deploy(&options).await.unwrap_err().to_string();
    assert!(
        refused.contains("cannot be changed in place, and its private_key changed"),
        "{refused}"
    );
    let account = account.lock().unwrap();
    assert_eq!(account.writes.len(), writes);
    assert_eq!(
        account.plain["mtls_certificates"][0]["private_key"],
        SECRET_CANARY
    );
}

fn widgets(account: &Shared, count: usize) {
    let mut account = account.lock().unwrap();
    let widgets = account
        .plain
        .entry("challenges/widgets".to_owned())
        .or_default();
    widgets.extend((0..count).map(|n| {
        serde_json::json!({
            "sitekey": format!("other-{n}"),
            "name": format!("other-{n}"),
            "domains": ["app.example.com"],
            "mode": "managed",
            "region": "world",
            "clearance_level": "no_clearance",
            "secret": "made",
        })
    }));
}

fn signup(name: &'static str) -> crate::turnstile::Widget {
    use crate::turnstile::{Mode, Widget};
    Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed).name(name)
}

#[tokio::test]
async fn an_object_on_a_later_page_is_found_and_never_forgotten_on_a_refused_delete() {
    use crate::turnstile::Widget;
    let (server, account) = simulator::account().await;
    account.lock().unwrap().per_page_cap = Some(25);
    widgets(&account, 30);
    let state = MemoryState::new();
    let app = |name: &'static str| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(signup(name));
                Ok(())
            })
    };
    let options = Options::stage("prod");
    let refused = app("other-27")
        .plan(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("--adopt"), "{refused}");
    app("keys").deploy(&options).await.unwrap();
    account.lock().unwrap().next_delete = Some(Deletion::Refused);
    assert!(app("keys").destroy(&options).await.is_err());
    let names: Vec<Value> = objects::<Widget>(&account)
        .iter()
        .map(|s| s["name"].clone())
        .collect();
    assert!(names.contains(&"keys".into()));
    app("keys").destroy(&options).await.unwrap();
    assert_eq!(objects::<Widget>(&account).len(), 30);
}

#[tokio::test]
async fn a_list_that_repeats_a_page_is_an_error_not_an_end() {
    let (server, account) = simulator::account().await;
    {
        let mut account = account.lock().unwrap();
        account.per_page_cap = Some(25);
        account.ignores_page = true;
    }
    widgets(&account, 30);
    let app = Stack::new("web")
        .state_key(spelter::Secret::new([7; 32]))
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.add(signup("other-27"));
            Ok(())
        });
    let error = app
        .plan(&Options::stage("prod"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("answered page 2 with objects it had already listed"),
        "{error}"
    );
}

#[tokio::test]
async fn a_delete_cloudflare_accepts_is_waited_for_before_the_replacement() {
    use crate::mtls::Certificate;
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |pem: &'static str| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(Certificate::new("Origin", pem).name("origin"));
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app("PEM-1").deploy(&options).await.unwrap();
    account.lock().unwrap().next_delete = Some(Deletion::Accepted(3));
    app("PEM-2").deploy(&options).await.unwrap();
    let now = objects::<Certificate>(&account);
    assert!(
        now.len() == 1 && now[0]["certificates"] == "PEM-2",
        "{now:?}"
    );

    account.lock().unwrap().next_delete = Some(Deletion::Accepted(1000));
    let cloud = Cloudflare::mock(server.uri()).account(ACCOUNT);
    let mut found = now[0].clone();
    found["account_id"] = ACCOUNT.into();
    let found: crate::mtls::CertificateAttrs = serde_json::from_value(found).unwrap();
    let waited =
        super::plain::delete::<Certificate>(cloud.api().await.unwrap(), ACCOUNT, &found).await;
    let error = waited.unwrap_err();
    assert_eq!(error.kind(), spelter::ErrorKind::NotReady);
    assert!(
        error
            .to_string()
            .contains("is still there after Cloudflare accepted its delete")
    );
}

fn deletes_first(plan: &spelter::Plan, id: &str) -> bool {
    let change = plan.change(id).unwrap();
    change.action == Action::Replace
        && format!("{:?}", change.removals[0].disposition) == "BeforeReplacement"
}

#[tokio::test]
async fn a_hand_named_widget_is_replaced_by_deleting_it_first() {
    use crate::turnstile::{Mode, Region, Widget};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |region: Region| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let widget =
                    Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed);
                cx.add(widget.name("signup").region(region));
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(Region::World).deploy(&options).await.unwrap();
    let before = objects::<Widget>(&account);
    let plan = app(Region::China).plan(&options).await.unwrap();
    assert!(deletes_first(&plan, "Signup"), "{plan:?}");
    app(Region::China).deploy(&options).await.unwrap();
    let after = objects::<Widget>(&account);
    assert!(
        after.len() == 1 && after[0]["region"] == "china",
        "{after:?}"
    );
    assert_ne!(after[0]["sitekey"], before[0]["sitekey"]);
}

#[tokio::test]
async fn a_hand_named_replacement_deletes_first_while_a_prop_is_unknown() {
    use crate::mtls::Certificate;
    use crate::turnstile::{Mode, Region, Widget};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |pem: &'static str, region: Region| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let widget = Widget::new("Key", vec!["app.example.com".to_owned()], Mode::Managed);
                let key = cx.add(widget.region(region));
                cx.add(
                    Certificate::new("Origin", pem)
                        .name("origin")
                        .private_key(&key.secret),
                );
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app("PEM-1", Region::World).deploy(&options).await.unwrap();
    let plan = app("PEM-2", Region::China).plan(&options).await.unwrap();
    assert!(deletes_first(&plan, "Origin"), "{plan:?}");
    app("PEM-2", Region::China).deploy(&options).await.unwrap();
    let now = objects::<Certificate>(&account);
    assert!(
        now.len() == 1 && now[0]["certificates"] == "PEM-2",
        "{now:?}"
    );
}

#[tokio::test]
async fn a_widget_renamed_in_place_is_updated() {
    use crate::turnstile::{Mode, Widget};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |name: Option<&'static str>| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let widget =
                    Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed);
                cx.add(match name {
                    Some(name) => widget.name(name),
                    None => widget,
                });
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(None).deploy(&options).await.unwrap();
    let before = objects::<Widget>(&account);
    for name in ["signup", "sign-up"] {
        let plan = app(Some(name)).plan(&options).await.unwrap();
        assert_eq!(plan.change("Signup").unwrap().action, Action::Update);
        app(Some(name)).deploy(&options).await.unwrap();
        let after = objects::<Widget>(&account);
        assert!(after.len() == 1 && after[0]["name"] == name, "{after:?}");
        assert_eq!(after[0]["sitekey"], before[0]["sitekey"]);
    }
    let plan = app(Some("sign-up")).plan(&options).await.unwrap();
    assert_eq!(plan.change("Signup").unwrap().action, Action::Noop);
}

#[tokio::test]
async fn adopting_an_object_whose_fixed_fields_differ_is_refused() {
    use crate::mtls::Certificate;
    use crate::turnstile::{Mode, Region, Widget};
    let (server, account) = simulator::account().await;
    {
        let mut account = account.lock().unwrap();
        account.plain.insert("challenges/widgets".to_owned(), vec![serde_json::json!({
            "sitekey": "theirs", "name": "signup", "domains": ["app.example.com"], "mode": "managed",
            "region": "china", "clearance_level": "no_clearance", "secret": "theirs"
        })]);
        account.plain.insert(
            "mtls_certificates".to_owned(),
            vec![serde_json::json!({
                "id": "theirs", "name": "origin", "certificates": "OLD-PEM\n", "ca": false
            })],
        );
    }
    let adopting = Options {
        adopt: true,
        ..Options::stage("prod")
    };
    let deploy = async |program: fn(&spelter::Scope)| {
        let app = Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(MemoryState::new())
            .program(move |cx| {
                program(&cx);
                async { Ok(()) }
            });
        app.deploy(&adopting)
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    };
    let writes = account.lock().unwrap().writes.len();
    let widget = deploy(|cx| {
        let widget = Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed);
        cx.add(widget.name("signup").region(Region::World));
    })
    .await
    .unwrap_err();
    assert!(
        widget.contains("has region \"china\" on Cloudflare, and the program declares \"world\""),
        "{widget}"
    );
    let certificate = deploy(|cx| {
        cx.add(Certificate::new("Origin", "NEW-PEM").name("origin"));
    })
    .await
    .unwrap_err();
    assert!(
        certificate.contains(
            "has certificates \"OLD-PEM\\n\" on Cloudflare, and the program declares \"NEW-PEM\""
        ),
        "{certificate}"
    );
    assert_eq!(account.lock().unwrap().writes.len(), writes);
    deploy(|cx| {
        cx.add(Certificate::new("Origin", "OLD-PEM").name("origin"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unsetting_a_field_sends_what_cloudflare_gives_it() {
    use crate::turnstile::{Clearance, Mode, Widget};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |clearance: Option<Clearance>| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let widget =
                    Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed);
                cx.add(match clearance {
                    Some(clearance) => widget.clearance_level(clearance),
                    None => widget,
                });
                Ok(())
            })
    };
    let options = Options::stage("prod");
    let clearance = || objects::<Widget>(&account)[0]["clearance_level"].clone();
    app(Some(Clearance::Managed))
        .deploy(&options)
        .await
        .unwrap();
    assert_eq!(clearance(), "managed");
    let plan = app(None).plan(&options).await.unwrap();
    assert_eq!(plan.change("Signup").unwrap().action, Action::Update);
    app(None).deploy(&options).await.unwrap();
    assert_eq!(clearance(), "no_clearance");
    assert_eq!(
        app(None)
            .plan(&options)
            .await
            .unwrap()
            .change("Signup")
            .unwrap()
            .action,
        Action::Noop
    );

    account
        .lock()
        .unwrap()
        .plain
        .get_mut("challenges/widgets")
        .unwrap()[0]["clearance_level"] = "interactive".into();
    let forced = Options {
        force: true,
        ..options.clone()
    };
    app(None).deploy(&forced).await.unwrap();
    assert_eq!(clearance(), "no_clearance");
}

#[tokio::test]
async fn a_store_that_holds_secrets_is_never_removed_and_nothing_else_goes_first() {
    use crate::secrets_store::Store;
    use crate::turnstile::{Mode, Widget};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |keep: bool| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                if keep {
                    cx.add(Widget::new(
                        "Signup",
                        vec!["app.example.com".to_owned()],
                        Mode::Managed,
                    ));
                    cx.add(Store::new("Keys"));
                }
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(true).deploy(&options).await.unwrap();
    let store = objects::<Store>(&account)[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    account.lock().unwrap().keep_secret(&store, "BY_HAND");
    let writes = account.lock().unwrap().writes.len();
    let refused = app(false).deploy(&options).await.unwrap_err().to_string();
    assert!(refused.contains("cannot be deleted while"), "{refused}");
    assert!(refused.contains("BY_HAND"), "{refused}");
    assert_eq!(account.lock().unwrap().writes.len(), writes);
    assert_eq!(objects::<Widget>(&account).len(), 1);
    let plan = app(true).plan(&options).await.unwrap().render(false);
    assert!(!plan.contains("every secret in it"), "{plan}");

    (account.lock().unwrap().plain).remove(&format!("secrets_store/stores/{store}/secrets"));
    app(false).deploy(&options).await.unwrap();
    assert!(objects::<Store>(&account).is_empty());
}

#[tokio::test]
async fn a_plan_that_repairs_drift_says_what_differs_and_what_it_sets() {
    use crate::turnstile::{Mode, Widget};
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = || {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(|cx| async move {
                cx.add(Widget::new(
                    "Signup",
                    vec!["app.example.com".to_owned()],
                    Mode::Managed,
                ));
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app().deploy(&options).await.unwrap();
    account
        .lock()
        .unwrap()
        .plain
        .get_mut("challenges/widgets")
        .unwrap()[0]["mode"] = "invisible".into();
    let forced = Options {
        force: true,
        ..options.clone()
    };
    let plan = app().plan(&forced).await.unwrap();
    assert_eq!(plan.change("Signup").unwrap().action, Action::Update);
    let text = plan.render(false);
    assert!(
        text.contains("mode is \"invisible\" on Cloudflare; this deploy sets it to \"managed\""),
        "{text}"
    );
}

#[tokio::test]
async fn a_read_cloudflare_answers_unknowingly_never_forgets_and_never_traps_the_stage() {
    use crate::secrets_store::Store;
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |retain: bool| {
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(spelter::ResourceExt::retain_if(Store::new("Keys"), retain));
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(false).deploy(&options).await.unwrap();
    account.lock().unwrap().reads_answer = Some((400, 9999));
    let refused = app(false).destroy(&options).await.unwrap_err().to_string();
    assert!(
        refused.contains("returned 400 Bad Request (code 9999)"),
        "{refused}"
    );
    assert!(
        refused.contains("declare it with .retain() and deploy"),
        "{refused}"
    );
    app(true).deploy(&options).await.unwrap();
    app(true).destroy(&options).await.unwrap();
    assert_eq!(objects::<Store>(&account).len(), 1);
}

#[tokio::test]
async fn a_managed_secret() {
    use crate::secrets_store::ManagedSecret;
    use spelter::testing::Canary;
    lifecycle::<ManagedSecret, ManagedSecret>(
        "Key",
        [
            || ManagedSecret::new("Key", STORE, Canary),
            || ManagedSecret::new("Key", STORE, Canary).name("KEY_RENAMED"),
            || ManagedSecret::new("Key", STORE, Canary).name("KEY"),
        ],
        "KEY",
        None,
    )
    .await;
}

#[tokio::test]
async fn a_managed_secrets_new_value_is_sent_alone_and_waited_on() {
    use crate::secrets_store::ManagedSecret;
    use spelter::testing::{Canary, SECRET_CANARY};
    let (server, account) = with_parents::<crate::secrets_store::ManagedSecret>().await;
    let state = MemoryState::new();
    let app = |canary: bool, comment: &'static str| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let secret = if canary {
                    ManagedSecret::new("Key", STORE, Canary)
                } else {
                    ManagedSecret::new("Key", STORE, OtherKey)
                };
                cx.add(secret.comment(comment));
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(true, "first").deploy(&options).await.unwrap();
    let made = objects::<ManagedSecret>(&account);
    assert_eq!(
        (&made[0]["value"], &made[0]["scopes"], &made[0]["status"]),
        (
            &SECRET_CANARY.into(),
            &serde_json::json!(["workers"]),
            &"active".into()
        )
    );
    let path = format!(
        "secrets_store/stores/{STORE}/secrets/{}",
        made[0]["id"].as_str().unwrap()
    );
    let writes = account.lock().unwrap().writes.len();

    let plan = app(false, "first").plan(&options).await.unwrap();
    assert_eq!(plan.change("Key").unwrap().action, Action::Update);
    assert!(!plan.render(false).contains("another key"));
    app(false, "first").deploy(&options).await.unwrap();
    let now = objects::<ManagedSecret>(&account);
    assert_eq!(
        (&now[0]["value"], &now[0]["status"]),
        (&"another key".into(), &"active".into())
    );
    assert_eq!(
        account.lock().unwrap().writes[writes..],
        [format!("PATCH {path}")]
    );

    app(false, "second").deploy(&options).await.unwrap();
    let now = objects::<ManagedSecret>(&account);
    assert_eq!(
        (&now[0]["comment"], &now[0]["value"]),
        (&"second".into(), &"another key".into())
    );
    assert_eq!(
        app(false, "second")
            .plan(&options)
            .await
            .unwrap()
            .change("Key")
            .unwrap()
            .action,
        Action::Noop
    );
    let state = app(false, "second").export_state(&options).await.unwrap();
    assert!(
        !serde_json::to_string(&state)
            .unwrap()
            .contains("another key")
    );
}

#[tokio::test]
async fn a_managed_secret_whose_name_is_taken_in_its_store_is_found_not_made_twice() {
    use crate::secrets_store::ManagedSecret;
    use spelter::testing::Canary;
    let (server, account) = with_parents::<crate::secrets_store::ManagedSecret>().await;
    account.lock().unwrap().keep_secret(STORE, "KEY");
    let app = Stack::new("web")
        .state_key(spelter::Secret::new([7; 32]))
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.add(ManagedSecret::new("Key", STORE, Canary).name("KEY"));
            Ok(())
        });
    let refused = app
        .plan(&Options::stage("prod"))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("--adopt"), "{refused}");
    assert_eq!(objects::<ManagedSecret>(&account).len(), 1);
}

mod a_worker_reads_a_managed_secret {
    use super::*;
    use crate::secrets_store::{ManagedSecret, Read, Store};
    use crate::worker::{Request, Response, Worker};
    use spelter::testing::Canary;

    spelter::declare! {
        pub Keys: Store = Store::new("Keys");
        pub Stripe: ManagedSecret = |cx: &Scope| {
            ManagedSecret::new("Stripe", cx.resolve::<Keys>().id.clone(), Canary)
        };
    }

    #[derive(spelter::Bindings)]
    pub struct Billing {
        stripe: Read<Stripe>,
    }

    async fn charge(billing: &Billing, _: Request) -> spelter::Result<Response> {
        let _ = &billing.stripe;
        Ok(Response::ok(""))
    }

    #[tokio::test]
    async fn bound_by_its_store_and_name_after_both_are_made() {
        use spelter::Bindings;
        let (server, account) = simulator::account().await;
        account.lock().unwrap().subdomain = Some("team".into());
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in [
            ("index.js", "import * as b from './bindings.js';"),
            ("bindings.js", "export function fetch() {}"),
        ] {
            std::fs::write(dir.path().join(file), text).unwrap();
        }
        let evidence = crate::build::evidence(&<Billing as Bindings<Worker>>::CONTRACT);
        std::fs::write(dir.path().join("index_bg.wasm"), evidence).unwrap();
        let prebuilt = spelter::Artifact::from_path(dir.path()).unwrap();
        let app = Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(MemoryState::new())
            .program(|cx| async move {
                cx.add(Worker::new("Billing").handler(charge));
                Ok(())
            });
        crate::build::PREBUILT
            .scope(prebuilt, app.deploy(&Options::stage("prod")))
            .await
            .unwrap();
        let account = account.lock().unwrap();
        let store = &account.plain["secrets_store/stores"][0];
        let secrets = &account.plain[&format!(
            "secrets_store/stores/{}/secrets",
            store["id"].as_str().unwrap()
        )];
        assert_eq!(secrets[0]["scopes"], serde_json::json!(["workers"]));
        let script = account.scripts.values().next().unwrap();
        let bound: Vec<&Value> = (script.metadata["bindings"].as_array().unwrap().iter())
            .filter(|binding| binding["type"] == "secrets_store_secret")
            .collect();
        assert_eq!(
            bound,
            [&serde_json::json!({
                "name": "STRIPE",
                "type": "secrets_store_secret",
                "store_id": store["id"],
                "secret_name": secrets[0]["name"],
            })]
        );
    }
}

#[tokio::test]
async fn the_accounts_one_store_is_looked_up_from_any_stage_and_a_second_is_refused_naming_it() {
    use crate::secrets_store::Store;
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let app = |lookup: bool, store: Store| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                let store = store.clone();
                async move {
                    let store = if lookup {
                        cx.lookup(store)
                    } else {
                        cx.add(store)
                    };
                    Ok(spelter::outputs! { id: store.id })
                }
            })
    };
    let keys = || Store::new("Keys");
    app(false, keys())
        .deploy(&Options::stage("prod"))
        .await
        .unwrap();
    let ours = objects::<Store>(&account)[0].clone();
    let (id, name) = (ours["id"].as_str().unwrap(), ours["name"].as_str().unwrap());
    let writes = account.lock().unwrap().writes.len();

    let staging = Options::stage("staging");
    let refused = app(false, keys())
        .deploy(&staging)
        .await
        .unwrap_err()
        .to_string();
    let named = format!("already has a Cloudflare.SecretsStore.Store named {name} (ID \"{id}\")");
    assert!(
        refused.contains(&named)
            && refused.contains("one per account")
            && refused.contains(&format!("`cx.lookup` and `.name(\"{name}\")`"))
            && refused.contains("--adopt"),
        "{refused}"
    );
    let qa = Options::stage("qa");
    let refused = app(true, keys()).plan(&qa).await.unwrap_err().to_string();
    assert!(refused.contains(&named), "{refused}");
    assert_eq!(account.lock().unwrap().writes.len(), writes);

    let found = app(true, keys().name(name)).deploy(&qa).await.unwrap();
    assert_eq!(found.output::<String>("id").unwrap(), id);
    assert_eq!(account.lock().unwrap().writes.len(), writes);
    assert_eq!(objects::<Store>(&account).len(), 1);
}

#[tokio::test]
async fn a_store_looked_up_in_local_development_is_a_stand_in() {
    use crate::secrets_store::Store;
    let dir = tempfile::tempdir().unwrap();
    let store = spelter::LocalState::new(dir.path().join("state"));
    let app = Stack::new("web").program(|cx| async move {
        let keys = cx.lookup(Store::new("Keys").name("default_secrets_store"));
        Ok(spelter::outputs! { name: keys.name })
    });
    let deploy = app.deploy_dev("dev", Cloudflare::local(), &store);
    let deployed = crate::local::ROOT
        .scope(dir.path().to_path_buf(), deploy)
        .await
        .unwrap();
    assert_eq!(
        deployed.output::<String>("name").unwrap(),
        "default_secrets_store"
    );
}

fn keys_and_key(
    server: &wiremock::MockServer,
    state: &MemoryState,
    declared: bool,
) -> spelter::App {
    use crate::secrets_store::{ManagedSecret, Store};
    use spelter::testing::Canary;
    Stack::new("web")
        .state_key(spelter::Secret::new([7; 32]))
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(state.clone())
        .program(move |cx| async move {
            if declared {
                let keys = cx.add(Store::new("Keys").name("keys"));
                cx.add(ManagedSecret::new("Key", keys.id.clone(), Canary));
            }
            Ok(())
        })
}

fn deletes_and_creates(account: &Shared, from: usize) -> Vec<String> {
    let account = account.lock().unwrap();
    account.writes[from..]
        .iter()
        .filter(|write| !write.starts_with("PATCH"))
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_store_and_its_secret_removed_together_go_secret_first() {
    use crate::secrets_store::Store;
    let (server, account) = simulator::account().await;
    let state = MemoryState::new();
    let options = Options::stage("prod");
    keys_and_key(&server, &state, true)
        .deploy(&options)
        .await
        .unwrap();
    let store = objects::<Store>(&account)[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let writes = account.lock().unwrap().writes.len();
    keys_and_key(&server, &state, false)
        .deploy(&options)
        .await
        .unwrap();
    let done = deletes_and_creates(&account, writes);
    assert_eq!(done.len(), 2, "{done:?}");
    assert!(done[0].starts_with(&format!("DELETE secrets_store/stores/{store}/secrets/")));
    assert_eq!(done[1], format!("DELETE secrets_store/stores/{store}"));
    assert!(objects::<Store>(&account).is_empty());
}

#[tokio::test]
async fn a_parent_id_that_is_not_one_is_refused_before_any_request() {
    use crate::secrets_store::ManagedSecret;
    use spelter::testing::Canary;
    let (server, account) = simulator::account().await;
    let app = Stack::new("web")
        .state_key(spelter::Secret::new([7; 32]))
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.add(ManagedSecret::new(
                "Key",
                "../../challenges/widgets",
                Canary,
            ));
            Ok(())
        });
    let refused = app
        .plan(&Options::stage("prod"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("store_id \"../../challenges/widgets\" is not a Cloudflare ID"),
        "{refused}"
    );
    let account = account.lock().unwrap();
    assert!(
        account.reads.is_empty() && account.writes.is_empty(),
        "{:?}",
        account.reads
    );
}

#[tokio::test]
async fn a_managed_secret_taken_over_without_a_record_is_given_the_declared_value() {
    use crate::secrets_store::ManagedSecret;
    use spelter::testing::{Canary, SECRET_CANARY};
    let (server, account) = with_parents::<crate::secrets_store::ManagedSecret>().await;
    let state = MemoryState::new();
    let app = |canary: bool, name: Option<&'static str>| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let secret = if canary {
                    ManagedSecret::new("Key", STORE, Canary)
                } else {
                    ManagedSecret::new("Key", STORE, OtherKey)
                };
                cx.add(match name {
                    Some(name) => secret.name(name),
                    None => secret,
                });
                Ok(())
            })
    };
    account.lock().unwrap().keep_secret(STORE, "EXISTING");
    let adopting = Options {
        adopt: true,
        ..Options::stage("prod")
    };
    app(true, Some("EXISTING")).deploy(&adopting).await.unwrap();
    assert_eq!(
        objects::<ManagedSecret>(&account)[0]["value"],
        SECRET_CANARY
    );
    let plan = app(true, Some("EXISTING"))
        .plan(&Options::stage("prod"))
        .await
        .unwrap();
    assert_eq!(plan.change("Key").unwrap().action, Action::Noop);
    app(true, Some("EXISTING"))
        .destroy(&Options::stage("prod"))
        .await
        .unwrap();

    let options = Options::stage("staging");
    account.lock().unwrap().lose_next_create = true;
    assert!(app(true, None).deploy(&options).await.is_err());
    app(false, None).deploy(&options).await.unwrap();
    let made = objects::<ManagedSecret>(&account);
    assert!(
        made.len() == 1 && made[0]["value"] == "another key",
        "{made:?}"
    );
}

#[tokio::test]
async fn a_comment_left_out_is_cleared_and_an_empty_one_is_no_drift() {
    use crate::secrets_store::ManagedSecret;
    use spelter::testing::Canary;
    let (server, account) = with_parents::<crate::secrets_store::ManagedSecret>().await;
    let state = MemoryState::new();
    let app = |comment: Option<&'static str>| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                let secret = ManagedSecret::new("Key", STORE, Canary);
                cx.add(match comment {
                    Some(comment) => secret.comment(comment),
                    None => secret,
                });
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app(None).deploy(&options).await.unwrap();
    assert_eq!(
        objects::<ManagedSecret>(&account)[0]["comment"],
        Value::Null
    );
    let plan = app(None).plan(&options).await.unwrap();
    assert_eq!(
        plan.change("Key").unwrap().action,
        Action::Noop,
        "{}",
        plan.render(false)
    );

    app(Some("first")).deploy(&options).await.unwrap();
    assert_eq!(objects::<ManagedSecret>(&account)[0]["comment"], "first");
    let writes = account.lock().unwrap().writes.len();
    app(None).deploy(&options).await.unwrap();
    assert_eq!(
        objects::<ManagedSecret>(&account)[0]["comment"],
        Value::Null
    );
    let sent = account.lock().unwrap().writes[writes..].to_vec();
    assert!(sent.len() == 1 && sent[0].starts_with("PATCH "), "{sent:?}");
    let plan = app(None).plan(&options).await.unwrap();
    assert_eq!(plan.change("Key").unwrap().action, Action::Noop);
}

#[tokio::test]
async fn scopes_are_a_set_sent_sorted_and_compared_in_any_order() {
    use crate::secrets_store::{ManagedSecret, SecretScope};
    use spelter::testing::Canary;
    let (server, account) = with_parents::<crate::secrets_store::ManagedSecret>().await;
    let state = MemoryState::new();
    let app = |comment: &'static str| {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(
                    ManagedSecret::new("Key", STORE, Canary)
                        .scopes(vec![SecretScope::Workers, SecretScope::AiGateway])
                        .comment(comment),
                );
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app("first").deploy(&options).await.unwrap();
    let scopes = || objects::<ManagedSecret>(&account)[0]["scopes"].clone();
    assert_eq!(scopes(), serde_json::json!(["ai_gateway", "workers"]));
    let plan = app("first").plan(&options).await.unwrap();
    assert_eq!(plan.change("Key").unwrap().action, Action::Noop);

    let secrets = collection::<ManagedSecret>();
    account.lock().unwrap().plain.get_mut(&secrets).unwrap()[0]["scopes"] =
        serde_json::json!(["workers", "ai_gateway"]);
    let plan = app("second").plan(&options).await.unwrap().render(false);
    assert!(!plan.contains("scopes is"), "{plan}");
    app("second").deploy(&options).await.unwrap();
    assert_eq!(scopes(), serde_json::json!(["workers", "ai_gateway"]));
}

#[tokio::test]
async fn a_secret_whose_store_was_made_again_is_gone_and_made_in_the_new_store() {
    use crate::secrets_store::{ManagedSecret, Store};
    use spelter::testing::Canary;
    let (server, account) = with_parents::<ManagedSecret>().await;
    let state = MemoryState::new();
    let app = || {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(|cx| async move {
                let keys = cx.lookup(Store::new("Keys").name("default_secrets_store"));
                cx.add(ManagedSecret::new("Key", keys.id.clone(), Canary));
                Ok(())
            })
    };
    let options = Options::stage("prod");
    app().deploy(&options).await.unwrap();
    assert_eq!(objects::<ManagedSecret>(&account).len(), 1);

    let again = "0000000000000000000000000000beef";
    {
        let mut account = account.lock().unwrap();
        account.plain.clear();
        let store = serde_json::json!({"id": again, "name": "default_secrets_store"});
        account
            .plain
            .insert("secrets_store/stores".to_owned(), vec![store]);
    }
    let plan = app().plan(&options).await.unwrap();
    assert!(plan.change("Key").is_some(), "{}", plan.render(false));
    app().deploy(&options).await.unwrap();
    let secrets = format!("secrets_store/stores/{again}/secrets");
    assert_eq!(account.lock().unwrap().plain[&secrets].len(), 1);
    app().destroy(&options).await.unwrap();
    assert!(account.lock().unwrap().plain[&secrets].is_empty());
    app().deploy(&options).await.unwrap();
    account.lock().unwrap().plain.clear();
    app().destroy(&options).await.unwrap();
}

fn managed(
    server: &wiremock::MockServer,
    state: &MemoryState,
    name: Option<&'static str>,
    canary: bool,
) -> spelter::App {
    use crate::secrets_store::ManagedSecret;
    use spelter::testing::Canary;
    Stack::new("web")
        .state_key(spelter::Secret::new([7; 32]))
        .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
        .state(state.clone())
        .program(move |cx| async move {
            let secret = if canary {
                ManagedSecret::new("Key", STORE, Canary)
            } else {
                ManagedSecret::new("Key", STORE, OtherKey)
            };
            cx.add(match name {
                Some(name) => secret.name(name),
                None => secret,
            });
            Ok(())
        })
}

#[tokio::test]
async fn a_write_still_pending_after_the_wait_is_finished_by_the_retry_and_sent_once() {
    use crate::secrets_store::ManagedSecret;
    for name in [None, Some("MY_SECRET")] {
        let (server, account) = with_parents::<ManagedSecret>().await;
        account.lock().unwrap().pending_reads = 150;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        managed(&server, &state, name, true)
            .deploy(&options)
            .await
            .unwrap();
        let made = objects::<ManagedSecret>(&account);
        assert_eq!(
            (made.len(), &made[0]["status"]),
            (1, &"active".into()),
            "{name:?}"
        );
        let writes: Vec<String> = account.lock().unwrap().writes.clone();
        assert!(
            writes.len() == 1 && writes[0].starts_with("POST "),
            "{writes:?}"
        );
        let one = format!(
            "{}/{}",
            collection::<ManagedSecret>(),
            made[0]["id"].as_str().unwrap()
        );
        let read = account
            .lock()
            .unwrap()
            .reads
            .iter()
            .filter(|r| **r == one)
            .count();
        assert!(read > 150, "{read}");

        managed(&server, &state, name, false)
            .deploy(&options)
            .await
            .unwrap();
        let now = objects::<ManagedSecret>(&account);
        assert_eq!(
            (&now[0]["value"], &now[0]["status"]),
            (&"another key".into(), &"active".into())
        );
        let writes = account.lock().unwrap().writes[1..].to_vec();
        assert!(
            writes.len() == 1 && writes[0].starts_with("PATCH "),
            "{writes:?}"
        );
        let plan = managed(&server, &state, name, false)
            .plan(&options)
            .await
            .unwrap();
        assert_eq!(plan.change("Key").unwrap().action, Action::Noop);
    }
}

#[tokio::test]
async fn a_deploy_stopped_while_a_write_is_pending_is_waited_for_by_the_next() {
    use crate::secrets_store::ManagedSecret;
    let (server, account) = with_parents::<ManagedSecret>().await;
    account.lock().unwrap().pending_reads = 1_000_000;
    let state = MemoryState::new();
    let options = Options::stage("prod");
    let first = managed(&server, &state, None, true);
    let stopped = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        first.deploy(&options),
    );
    assert!(stopped.await.is_err());
    {
        let mut account = account.lock().unwrap();
        account.pending_reads = 3;
        let secrets = collection::<ManagedSecret>();
        account.plain.get_mut(&secrets).unwrap()[0]["settling"] = 3.into();
    }
    let reads = account.lock().unwrap().reads.len();
    managed(&server, &state, None, true)
        .deploy(&options)
        .await
        .unwrap();
    let made = objects::<ManagedSecret>(&account);
    assert_eq!((made.len(), &made[0]["status"]), (1, &"active".into()));
    let one = format!(
        "{}/{}",
        collection::<ManagedSecret>(),
        made[0]["id"].as_str().unwrap()
    );
    let read = account.lock().unwrap().reads[reads..]
        .iter()
        .filter(|r| **r == one)
        .count();
    assert!(read >= 4, "{read}");
}
