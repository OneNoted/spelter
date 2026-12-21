mod common;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use common::{Cloud, Widget, app, options};
use spelter::prelude::*;
use spelter::{
    Action, Apply, Delete, Evidence, Found, Identity, Mark, Marks, MemoryState, Observe, Parent,
    Provider,
};

static HOSTS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

#[derive(Clone, Default)]
struct Hosts;

#[spelter::attrs]
struct HostAttrs {
    name: String,
}

#[spelter::resource("Test.Host", attrs = HostAttrs, provider = Hosts)]
struct Host {}

spelter::manages!(Hosts: Host);

impl Provider<Host> for Hosts {
    fn physical_key(&self, identity: Identity<'_>, _: &HostProps) -> Result<String> {
        Ok(identity.physical_name())
    }

    async fn observe(&self, request: Observe<'_, Host>) -> Result<Option<Found<HostAttrs>>> {
        let name = request.identity.physical_name();
        let found = HOSTS.lock().unwrap().contains(&name);
        let evidence = Evidence {
            mark: Mark {
                instance: Some(request.identity.instance.to_owned()),
                ..Mark::default()
            },
            writes: Marks {
                instance: true,
                ..Marks::NONE
            },
            ..Evidence::default()
        };
        Ok(found.then(|| Found::new(HostAttrs { name }, evidence)))
    }

    async fn apply(&self, request: Apply<'_, Host>) -> Result<HostAttrs> {
        let name = request.identity.physical_name();
        HOSTS.lock().unwrap().insert(name.clone());
        Ok(HostAttrs { name })
    }

    async fn delete(&self, request: Delete<'_, Host>) -> Result<()> {
        HOSTS
            .lock()
            .unwrap()
            .remove(&request.identity.physical_name());
        Ok(())
    }
}

static KEYS: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

#[derive(Clone, Default)]
struct Keys;

#[spelter::attrs]
struct KeyAttrs {
    name: String,
    value: Secret,
}

/// A key whose value only state holds, so it cannot be made again.
#[spelter::resource("Test.Key", attrs = KeyAttrs, provider = Keys)]
struct Key {
    #[prop(immutable)]
    name: String,
}

spelter::manages!(Keys: Key);

impl Provider<Key> for Keys {
    fn physical_key(&self, _: Identity<'_>, props: &KeyProps) -> Result<String> {
        Ok(props.name.clone())
    }

    async fn observe(&self, request: Observe<'_, Key>) -> Result<Option<Found<PublicKeyAttrs>>> {
        let name = request.props.name.clone();
        let owner = KEYS.lock().unwrap().get(&name).cloned();
        Ok(owner.map(|owner| {
            let evidence = Evidence {
                mark: Mark {
                    instance: Some(owner),
                    ..Mark::default()
                },
                writes: Marks {
                    instance: true,
                    ..Marks::NONE
                },
                ..Evidence::default()
            };
            Found::new(PublicKeyAttrs { name }, evidence)
        }))
    }

    async fn apply(&self, request: Apply<'_, Key>) -> Result<KeyAttrs> {
        let name = request.props.name.clone();
        let instance = request.identity.instance.to_owned();
        KEYS.lock().unwrap().insert(name.clone(), instance);
        Ok(KeyAttrs {
            name,
            value: Secret::new("only state holds this".to_owned()),
        })
    }

    async fn delete(&self, request: Delete<'_, Key>) -> Result<()> {
        KEYS.lock().unwrap().remove(&request.props.name);
        Ok(())
    }
}

fn keyed(state: &MemoryState, key: Option<(&'static str, bool)>) -> spelter::App {
    Stack::new("test")
        .provide(Keys)
        .state(state.clone())
        .state_key(Secret::new([3; 32]))
        .program(move |cx| async move {
            if let Some((name, protect)) = key {
                cx.add(Key::new("Signing").name(name).protect_if(protect));
            }
            Ok(outputs! {})
        })
}

async fn forget_signing(app: &spelter::App) -> (spelter::Result<bool>, Option<String>) {
    let asked = RefCell::new(None);
    let result = app
        .confirm_forget(&options(), "Signing", |question| {
            *asked.borrow_mut() = Some(question.to_owned());
            true
        })
        .await;
    (result, asked.into_inner())
}

fn site(cloud: &Cloud, state: &MemoryState, protect: bool) -> spelter::App {
    app(cloud, state, move |cx| async move {
        let data = cx.add(Widget::new("Data").size(1u32).protect_if(protect));
        cx.add(Widget::new("Api").name("server").label(&data.name));
        Ok(outputs! {})
    })
}

async fn data_name(app: &spelter::App) -> String {
    let rows = app.resources(&options()).await.unwrap();
    let data = rows.iter().find(|row| row.id() == "Data").unwrap();
    data.current().attrs().unwrap()["name"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn taken(cloud: &Cloud, name: &str) {
    let mut cloud = cloud.0.lock().unwrap();
    cloud.widgets.get_mut(name).unwrap().owner = Some("someone-else".into());
}

async fn forget(app: &spelter::App) -> (spelter::Result<bool>, Option<String>) {
    let asked = RefCell::new(None);
    let result = app
        .confirm_forget(&options(), "Data", |question| {
            *asked.borrow_mut() = Some(question.to_owned());
            true
        })
        .await;
    (result, asked.into_inner())
}

#[tokio::test]
async fn a_row_others_depend_on_stays_while_its_object_is_this_stacks() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = site(&cloud, &state, false);
    app.deploy(&options()).await.unwrap();
    let name = data_name(&app).await;
    cloud.0.lock().unwrap().observations.clear();
    let (result, asked) = forget(&app).await;
    let refused = result.unwrap_err().to_string();
    assert!(refused.contains("Api still depends on Data"), "{refused}");
    assert_eq!(asked, None);
    assert_eq!(cloud.0.lock().unwrap().observations, [name]);
    assert_eq!(app.resources(&options()).await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_row_whose_object_changed_hands_is_forgotten_and_its_dependent_follows_the_next_deploy() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = site(&cloud, &state, false);
    app.deploy(&options()).await.unwrap();
    let old = data_name(&app).await;
    taken(&cloud, &old);
    let (result, asked) = forget(&app).await;
    assert!(result.unwrap());
    let asked = asked.unwrap();
    assert!(
        asked.contains(
            "Api depends on Data: if Data is still declared, the next deploy makes it again and updates Api to it"
        ),
        "{asked}"
    );
    assert_eq!(app.resources(&options()).await.unwrap().len(), 1);
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.change("Data").unwrap().action,
        Action::Create,
        "{plan}"
    );
    assert_eq!(plan.change("Api").unwrap().action, Action::Update, "{plan}");
    app.deploy(&options()).await.unwrap();
    let made = data_name(&app).await;
    assert_ne!(made, old);
    assert_eq!(cloud.get("server").unwrap().label, made);
    let left = cloud.get(&old).unwrap();
    assert_eq!(left.owner.as_deref(), Some("someone-else"));
    assert!(app.plan(&options()).await.unwrap().is_noop());
}

#[tokio::test]
async fn a_protected_row_whose_object_changed_hands_stays() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = site(&cloud, &state, true);
    app.deploy(&options()).await.unwrap();
    taken(&cloud, &data_name(&app).await);
    let (result, asked) = forget(&app).await;
    let refused = result.unwrap_err().to_string();
    assert!(
        refused.contains("cannot forget protected or unfinished resource Data"),
        "{refused}"
    );
    assert_eq!(asked, None);
    assert_eq!(app.resources(&options()).await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_protected_row_whose_object_was_replaced_can_be_adopted_or_forgotten() {
    for adopt in [true, false] {
        let (cloud, state) = (Cloud::default(), MemoryState::new());
        let app = site(&cloud, &state, true);
        app.deploy(&options()).await.unwrap();
        let name = data_name(&app).await;
        {
            let mut cloud = cloud.0.lock().unwrap();
            cloud.widgets.get_mut(&name).unwrap().owner = None;
            cloud.replaced.insert(name.clone());
        }
        if adopt {
            let adopting = spelter::Options {
                adopt: true,
                force: true,
                ..options()
            };
            app.deploy(&adopting).await.unwrap();
            let rows = app.resources(&options()).await.unwrap();
            assert!(rows.iter().any(|row| row.id() == "Data" && row.protect()));
            assert!(cloud.get(&name).unwrap().owner.is_some());
            assert!(app.plan(&options()).await.unwrap().is_noop());
            continue;
        }
        let (result, asked) = forget(&app).await;
        assert!(result.unwrap());
        let asked = asked.unwrap();
        assert!(
            asked.contains(
                "Its recorded object is gone and another stands in its place; that one stays."
            ) && asked.contains("Api depends on Data"),
            "{asked}"
        );
        assert_eq!(app.resources(&options()).await.unwrap().len(), 1);
        assert_eq!(cloud.get(&name).unwrap().owner, None);
    }
}

#[tokio::test]
async fn a_protected_row_with_unfinished_work_whose_object_was_replaced_is_forgotten() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = site(&cloud, &state, true);
    app.deploy(&options()).await.unwrap();
    let name = data_name(&app).await;
    let rows = app.resources(&options()).await.unwrap();
    let mut row =
        spelter::serde_json::to_value(rows.iter().find(|r| r.id() == "Data").unwrap()).unwrap();
    row["status"] = spelter::serde_json::json!({"pending": "update"});
    let row: spelter::Row = spelter::serde_json::from_value(row).unwrap();
    let lock = spelter::StateStore::lock(&state, "test", "unit")
        .await
        .unwrap();
    lock.put(&row).await.unwrap();
    drop(lock);
    {
        let mut cloud = cloud.0.lock().unwrap();
        cloud.widgets.get_mut(&name).unwrap().owner = None;
        cloud.replaced.insert(name.clone());
    }
    let (result, asked) = forget(&app).await;
    assert!(result.unwrap(), "{asked:?}");
    assert_eq!(app.resources(&options()).await.unwrap().len(), 1);
    assert_eq!(cloud.get(&name).unwrap().owner, None);
}

fn regional(cloud: &Cloud, state: &MemoryState, region: Option<&'static str>) -> spelter::App {
    app(cloud, state, move |cx| async move {
        if let Some(region) = region {
            cx.add(Widget::new("Data").region(region));
        }
        Ok(outputs! {})
    })
}

/// Deploys Data, replaces it with a new generation whose predecessor
/// cannot be deleted yet, and has someone replace the new generation's
/// object. Gives the earlier generation's object and the current one.
async fn unfinished_and_replaced(cloud: &Cloud, state: &MemoryState) -> (String, String) {
    let first = regional(cloud, state, Some("eu"));
    first.deploy(&options()).await.unwrap();
    let earlier = data_name(&first).await;
    cloud.0.lock().unwrap().refuse_delete = true;
    let moved = regional(cloud, state, Some("us"));
    let interrupted = moved.deploy(&options()).await.unwrap_err().to_string();
    assert!(
        interrupted.contains("deletion interrupted"),
        "{interrupted}"
    );
    cloud.0.lock().unwrap().refuse_delete = false;
    let rows = moved.resources(&options()).await.unwrap();
    assert_eq!(rows[0].retired().len(), 1);
    let current = data_name(&moved).await;
    assert_ne!(current, earlier);
    let mut cloud = cloud.0.lock().unwrap();
    cloud.widgets.get_mut(&current).unwrap().owner = None;
    cloud.replaced.insert(current.clone());
    (earlier, current)
}

#[tokio::test]
async fn an_unprotected_unfinished_row_whose_object_was_replaced_is_finished_by_its_removal() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let (earlier, current) = unfinished_and_replaced(&cloud, &state).await;
    let app = regional(&cloud, &state, Some("us"));
    let (result, asked) = forget(&app).await;
    assert_eq!(
        result.map_err(|error| error.to_string()),
        Err("cannot forget unfinished resource Data: its recorded object is gone and another stands in its place. Remove Data from the program and run cargo spelter deploy --stage unit, which forgets it, leaves that other object where it is and deletes what its earlier generations left".to_owned())
    );
    assert_eq!(asked, None);
    assert_eq!(app.resources(&options()).await.unwrap().len(), 1);
    assert!(cloud.get(&earlier).is_some());

    cloud.clear_log();
    let removal = regional(&cloud, &state, None);
    let plan = removal.plan(&options()).await.unwrap();
    assert_eq!(
        plan.change("Data").unwrap().action,
        Action::Forget,
        "{plan}"
    );
    removal.deploy(&options()).await.unwrap();
    assert!(removal.resources(&options()).await.unwrap().is_empty());
    assert_eq!(cloud.log(), ["delete Data"]);
    assert!(cloud.get(&earlier).is_none());
    assert_eq!(cloud.get(&current).unwrap().owner, None);
}

#[tokio::test]
async fn a_protected_row_whose_object_was_replaced_is_forgotten_with_generations_left_to_delete() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let (earlier, current) = unfinished_and_replaced(&cloud, &state).await;
    let app = regional(&cloud, &state, Some("us"));
    let rows = app.resources(&options()).await.unwrap();
    let mut row = spelter::serde_json::to_value(&rows[0]).unwrap();
    row["protect"] = spelter::serde_json::json!(true);
    let row: spelter::Row = spelter::serde_json::from_value(row).unwrap();
    assert!(row.protect() && row.retired().len() == 1);
    let lock = spelter::StateStore::lock(&state, "test", "unit")
        .await
        .unwrap();
    lock.put(&row).await.unwrap();
    drop(lock);
    let (result, asked) = forget(&app).await;
    assert!(result.unwrap(), "{asked:?}");
    assert!(
        asked.unwrap().contains(
            "Its recorded object is gone and another stands in its place; that one stays."
        )
    );
    assert!(app.resources(&options()).await.unwrap().is_empty());
    assert!(cloud.get(&earlier).is_some());
    assert_eq!(cloud.get(&current).unwrap().owner, None);
}

#[tokio::test]
async fn a_protected_object_that_cannot_be_made_again_and_is_gone_can_be_forgotten() {
    let state = MemoryState::new();
    let protected = keyed(&state, Some(("signing-gone", true)));
    protected.deploy(&options()).await.unwrap();
    KEYS.lock().unwrap().remove("signing-gone");

    let refusals = [
        protected.deploy(&options()).await,
        keyed(&state, Some(("signing-rotated", true)))
            .deploy(&options())
            .await,
        keyed(&state, None).deploy(&options()).await,
        keyed(&state, Some(("signing-gone", false)))
            .deploy(&options())
            .await,
    ];
    for (refused, says) in refusals.into_iter().zip([
        "Signing: its object disappeared",
        "protected",
        "protected",
        "Signing: its object disappeared",
    ]) {
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(says), "{refused}");
    }

    let (result, asked) = forget_signing(&protected).await;
    assert_eq!(result.map_err(|error| error.to_string()), Ok(true));
    let asked = asked.unwrap();
    assert!(
        asked.contains(
            " Its object is gone and cannot be made again, and the secret state holds for it is forgotten with it."
        ),
        "{asked}"
    );
    assert!(protected.resources(&options()).await.unwrap().is_empty());
    protected.deploy(&options()).await.unwrap();
    assert!(KEYS.lock().unwrap().contains_key("signing-gone"));
    assert!(protected.plan(&options()).await.unwrap().is_noop());
}

#[tokio::test]
async fn a_gone_object_that_cannot_be_made_again_says_what_is_open_to_it() {
    for protect in [false, true] {
        let state = MemoryState::new();
        let name = if protect { "open-protected" } else { "open" };
        let app = keyed(&state, Some((name, protect)));
        app.deploy(&options()).await.unwrap();
        KEYS.lock().unwrap().remove(name);
        let refused = app.deploy(&options()).await.unwrap_err().to_string();
        let open = if protect {
            "Restore the original object. While Signing is protected, a new name is not open to it. To forget Signing: cargo spelter state delete Signing"
        } else {
            "Restore the original object or rotate to a new name before deploying"
        };
        assert_eq!(refused, format!("Signing: its object disappeared. {open}"));
    }

    let state = MemoryState::new();
    let app = keyed(&state, Some(("unfinished", false)));
    app.deploy(&options()).await.unwrap();
    KEYS.lock().unwrap().remove("unfinished");
    let rows = app.resources(&options()).await.unwrap();
    let mut row = spelter::serde_json::to_value(&rows[0]).unwrap();
    row["status"] = spelter::serde_json::json!({"pending": "update"});
    let row: spelter::Row = spelter::serde_json::from_value(row).unwrap();
    let lock = spelter::StateStore::lock(&state, "test", "unit")
        .await
        .unwrap();
    lock.put(&row).await.unwrap();
    drop(lock);
    let (result, asked) = forget_signing(&app).await;
    assert_eq!(
        result.map_err(|error| error.to_string()),
        Err("cannot forget unfinished resource Signing: its object is gone and cannot be made again. Remove Signing from the program and run cargo spelter deploy --stage unit, which forgets it and deletes what its earlier generations left".to_owned())
    );
    assert_eq!(asked, None);
    keyed(&state, None).deploy(&options()).await.unwrap();
    assert!(app.resources(&options()).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_row_whose_object_cannot_be_read_stays_and_says_why() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = site(&cloud, &state, false);
    app.deploy(&options()).await.unwrap();
    cloud.0.lock().unwrap().unreachable = true;
    let (result, asked) = forget(&app).await;
    let refused = result.unwrap_err().to_string();
    assert!(
        refused.contains("could not check whether Data is still this stack's")
            && refused.contains("the test cloud does not answer"),
        "{refused}"
    );
    assert_eq!(asked, None);
    assert_eq!(app.resources(&options()).await.unwrap().len(), 2);
}

fn hosted(cloud: &Cloud, state: &MemoryState, west: bool) -> spelter::App {
    let stack = Stack::new("test")
        .provide(cloud.clone())
        .state(state.clone());
    let stack = if west {
        stack.provide_as("west", Hosts)
    } else {
        stack
    };
    stack.program(move |cx| async move {
        let host = if west {
            Host::new("Host").provider("west")
        } else {
            Host::new("Host")
        };
        cx.add(host);
        let data = cx.add(Widget::new("Data").size(1u32));
        cx.add(Widget::new("Api").name("server").label(&data.name));
        Ok(outputs! {})
    })
}

async fn owned_through_host(app: &spelter::App, cloud: &Cloud) {
    let rows = app.resources(&options()).await.unwrap();
    let host = rows.iter().find(|row| row.id() == "Host").unwrap();
    let parent = Parent {
        kind: "Test.Host".into(),
        address: host.current().attrs().unwrap()["name"]
            .as_str()
            .unwrap()
            .to_owned(),
        mark: Mark {
            instance: Some(host.current().instance().to_owned()),
            ..Mark::default()
        },
    };
    let data = data_name(app).await;
    cloud.0.lock().unwrap().parents.insert(data, parent);
}

#[tokio::test]
async fn a_row_owned_through_its_parent_stays_while_the_parent_is_this_stacks() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = hosted(&cloud, &state, false);
    app.deploy(&options()).await.unwrap();
    owned_through_host(&app, &cloud).await;
    let checker = common::app(&cloud, &state, |_| async { Ok(outputs! {}) });
    let asked = RefCell::new(None);
    let result = checker
        .confirm_forget(&options(), "Data", |question| {
            *asked.borrow_mut() = Some(question.to_owned());
            true
        })
        .await;
    let refused = result.unwrap_err().to_string();
    assert!(refused.contains("Api still depends on Data"), "{refused}");
    assert_eq!(asked.into_inner(), None);
    assert_eq!(app.resources(&options()).await.unwrap().len(), 3);
}

#[tokio::test]
async fn a_row_whose_parent_cannot_be_checked_stays_and_says_why() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = hosted(&cloud, &state, true);
    app.deploy(&options()).await.unwrap();
    owned_through_host(&app, &cloud).await;
    let checker = common::app(&cloud, &state, |_| async { Ok(outputs! {}) });
    let refused = checker
        .confirm_forget(&options(), "Data", |_| true)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("could not check whether Data is still this stack's")
            && refused.contains("cannot check whether")
            && refused.contains("west"),
        "{refused}"
    );
    assert_eq!(app.resources(&options()).await.unwrap().len(), 3);
}

#[tokio::test]
async fn a_row_read_through_another_destination_stays_and_says_where_it_belongs() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    cloud.0.lock().unwrap().destination = Some("cluster-a".into());
    let app = site(&cloud, &state, false);
    app.deploy(&options()).await.unwrap();
    let name = data_name(&app).await;
    cloud.0.lock().unwrap().destination = Some("cluster-b".into());
    taken(&cloud, &name);
    let (result, asked) = forget(&app).await;
    let refused = result.unwrap_err().to_string();
    assert!(
        refused.contains("Data belongs to destination \"cluster-a\""),
        "{refused}"
    );
    assert_eq!(asked, None);
    assert_eq!(app.resources(&options()).await.unwrap().len(), 2);
}
