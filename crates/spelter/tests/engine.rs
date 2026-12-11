//! The engine's lifecycle, against a pretend cloud.

mod common;

use std::sync::Arc;

use common::{Cloud, Widget, app, options};
use spelter::prelude::*;
use spelter::{Action, MemoryState, Options, Status};

fn setup() -> (Cloud, Arc<MemoryState>) {
    (Cloud::default(), Arc::new(MemoryState::new()))
}

#[tokio::test]
async fn first_deploy_creates_and_returns_outputs() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let widget = cx.add(Widget::new("Main").size(3u32));
        Ok(outputs! { name: widget.name, size: widget.size })
    });

    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.count(Action::Create), 1);
    assert!(
        cloud.names().is_empty(),
        "planning must not touch the cloud"
    );

    let deployment = app.deploy(&options()).await.unwrap();
    let name: String = deployment.output("name").unwrap();
    assert!(
        name.starts_with("test-Main-unit-"),
        "unexpected physical name {name}"
    );
    assert_eq!(deployment.output::<u32>("size").unwrap(), 3);
    assert_eq!(cloud.get(&name).unwrap().size, 3);
    assert_eq!(deployment.action("Main"), Some(Action::Create));
}

#[tokio::test]
async fn second_deploy_with_no_changes_calls_no_provider() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Main").size(3u32));
        Ok(())
    });
    app.deploy(&options()).await.unwrap();
    cloud.clear_log();

    assert!(app.plan(&options()).await.unwrap().is_noop());
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(deployment.action("Main"), Some(Action::Noop));
    assert!(
        cloud.log().is_empty(),
        "unexpected calls: {:?}",
        cloud.log()
    );
}

#[tokio::test]
async fn an_output_passed_as_a_prop_orders_the_deploy_and_carries_the_value() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let handle = cx.scope("later").add(Widget::new("First").size(7u32));
        let second = cx.add(
            Widget::new("Second")
                .label(interpolate!("next to {}", handle.name))
                .size(handle.size.map(|size| size + 1)),
        );
        Ok(outputs! { second: second.name })
    });

    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["create later/First", "create Second"]);
    let second: String = deployment.output("second").unwrap();
    let stored = cloud.get(&second).unwrap();
    assert_eq!(stored.size, 8);
    assert!(
        stored.label.starts_with("next to test-later-First-unit-"),
        "{}",
        stored.label
    );
}

#[tokio::test]
async fn a_changed_prop_updates_in_place() {
    let (cloud, state) = setup();
    let size = Arc::new(std::sync::atomic::AtomicU32::new(1));
    let program_size = size.clone();
    let app = app(&cloud, &state, move |cx| {
        let size = program_size.load(std::sync::atomic::Ordering::SeqCst);
        async move {
            let widget = cx.add(Widget::new("Main").size(size));
            Ok(outputs! { name: widget.name })
        }
    });
    let before: String = app
        .deploy(&options())
        .await
        .unwrap()
        .output("name")
        .unwrap();

    size.store(5, std::sync::atomic::Ordering::SeqCst);
    let plan = app.plan(&options()).await.unwrap();
    let change = plan.change("Main").unwrap();
    assert_eq!(change.action, Action::Update);
    assert_eq!(change.props.len(), 1);
    assert_eq!(change.props[0].path, "size");

    let deployment = app.deploy(&options()).await.unwrap();
    let after: String = deployment.output("name").unwrap();
    assert_eq!(before, after, "an update keeps the physical name");
    assert_eq!(cloud.get(&after).unwrap().size, 5);
    assert_eq!(cloud.log(), ["create Main", "update Main"]);
}

#[tokio::test]
async fn an_immutable_prop_replaces_and_dependents_move_before_the_old_one_is_deleted() {
    let (cloud, state) = setup();
    let region = Arc::new(std::sync::Mutex::new("eu".to_string()));
    let program_region = region.clone();
    let app = app(&cloud, &state, move |cx| {
        let region = program_region.lock().unwrap().clone();
        async move {
            let base = cx.add(Widget::new("Base").region(region));
            let user = cx.add(Widget::new("User").label(base.name.clone()));
            Ok(outputs! { base: base.name, user: user.name })
        }
    });
    let first = app.deploy(&options()).await.unwrap();
    let old_base: String = first.output("base").unwrap();
    cloud.clear_log();

    *region.lock().unwrap() = "us".to_string();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Base").unwrap().action, Action::Replace);
    assert_eq!(plan.change("User").unwrap().action, Action::Update);

    let second = app.deploy(&options()).await.unwrap();
    let new_base: String = second.output("base").unwrap();
    let user: String = second.output("user").unwrap();
    assert_ne!(old_base, new_base, "a replacement gets a new physical name");
    assert_eq!(cloud.log(), ["create Base", "update User", "delete Base"]);
    assert!(cloud.get(&old_base).is_none());
    assert_eq!(cloud.get(&new_base).unwrap().region, "us");
    assert_eq!(cloud.get(&user).unwrap().label, new_base);

    let rows = app.resources(&options()).await.unwrap();
    assert!(
        rows.iter()
            .all(|row| row.old.is_empty() && row.status == Status::Created)
    );
}

#[tokio::test]
async fn resources_removed_from_the_program_are_deleted_dependents_first() {
    let (cloud, state) = setup();
    let keep = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let program_keep = keep.clone();
    let app = app(&cloud, &state, move |cx| {
        let keep = program_keep.load(std::sync::atomic::Ordering::SeqCst);
        async move {
            cx.add(Widget::new("Stays"));
            if keep {
                let base = cx.add(Widget::new("Base"));
                let middle = cx.add(Widget::new("Middle").label(base.name.clone()));
                cx.add(Widget::new("Top").label(middle.name.clone()));
            }
            Ok(())
        }
    });
    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 4);
    cloud.clear_log();

    keep.store(false, std::sync::atomic::Ordering::SeqCst);
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.count(Action::Delete), 3);
    assert_eq!(plan.change("Stays").unwrap().action, Action::Noop);

    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["delete Top", "delete Middle", "delete Base"]);
    assert_eq!(cloud.names().len(), 1);
}

#[tokio::test]
async fn destroy_deletes_everything_and_clears_state() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let base = cx.add(Widget::new("Base"));
        cx.add(Widget::new("User").label(base.name.clone()));
        Ok(outputs! { base: base.name })
    });
    app.deploy(&options()).await.unwrap();
    assert!(app.outputs(&options()).await.unwrap().is_some());
    cloud.clear_log();

    let plan = app.plan_destroy(&options()).await.unwrap();
    assert_eq!(plan.count(Action::Delete), 2);
    app.destroy(&options()).await.unwrap();

    assert_eq!(cloud.log(), ["delete User", "delete Base"]);
    assert!(cloud.names().is_empty());
    assert!(app.resources(&options()).await.unwrap().is_empty());
    assert!(app.outputs(&options()).await.unwrap().is_none());
    assert!(app.stages().await.unwrap().is_empty());
}

#[tokio::test]
async fn stages_are_isolated() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let widget = cx.add(Widget::new("Main").label(cx.stage().to_string()));
        Ok(outputs! { name: widget.name })
    });
    let dev: String = app
        .deploy(&Options::stage("dev"))
        .await
        .unwrap()
        .output("name")
        .unwrap();
    let prod: String = app
        .deploy(&Options::stage("prod"))
        .await
        .unwrap()
        .output("name")
        .unwrap();
    assert_ne!(dev, prod);
    assert_eq!(cloud.get(&prod).unwrap().label, "prod");

    app.destroy(&Options::stage("dev")).await.unwrap();
    assert!(cloud.get(&dev).is_none());
    assert!(
        cloud.get(&prod).is_some(),
        "destroying dev must not touch prod"
    );
    assert_eq!(app.stages().await.unwrap(), ["prod"]);
}

#[tokio::test]
async fn a_failure_skips_dependents_keeps_the_rest_and_the_next_deploy_resumes() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let broken = cx.add(Widget::new("Broken"));
        cx.add(Widget::new("Dependent").label(broken.name.clone()));
        cx.add(Widget::new("Independent"));
        Ok(())
    });
    cloud.fail(&["Broken"]);

    let error = app.deploy(&options()).await.unwrap_err().to_string();
    assert!(
        error.contains("Broken: the pretend cloud refused Broken"),
        "{error}"
    );
    assert_eq!(cloud.log(), ["create Independent"]);

    let rows = app.resources(&options()).await.unwrap();
    let broken = rows.iter().find(|row| row.fqn == "Broken").unwrap();
    assert_eq!(broken.status, Status::Creating);
    assert!(rows.iter().all(|row| row.fqn != "Dependent"));
    let instance = broken.instance_id.clone();

    cloud.fail(&[]);
    cloud.clear_log();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Broken").unwrap().action, Action::Create);
    assert_eq!(plan.change("Independent").unwrap().action, Action::Noop);

    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["create Broken", "create Dependent"]);
    let rows = app.resources(&options()).await.unwrap();
    let broken = rows.iter().find(|row| row.fqn == "Broken").unwrap();
    assert_eq!(broken.status, Status::Created);
    assert_eq!(
        broken.instance_id, instance,
        "the retry reuses the instance, so the name is the same"
    );
}

#[tokio::test]
async fn a_failed_deploy_does_not_delete_what_is_no_longer_declared() {
    let (cloud, state) = setup();
    let second = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let program_second = second.clone();
    let app = app(&cloud, &state, move |cx| {
        let second = program_second.load(std::sync::atomic::Ordering::SeqCst);
        async move {
            if second {
                cx.add(Widget::new("New"));
            } else {
                cx.add(Widget::new("Old"));
            }
            Ok(())
        }
    });
    app.deploy(&options()).await.unwrap();

    second.store(true, std::sync::atomic::Ordering::SeqCst);
    cloud.fail(&["New"]);
    let error = app.deploy(&options()).await.unwrap_err().to_string();
    assert!(error.contains("left in place"), "{error}");
    assert_eq!(cloud.names().len(), 1, "Old must survive a failed deploy");

    cloud.fail(&[]);
    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 1);
    assert!(cloud.names()[0].contains("-New-"));
}

#[tokio::test]
async fn an_interrupted_update_runs_again_even_if_the_props_now_match_state() {
    let (cloud, state) = setup();
    let size = Arc::new(std::sync::atomic::AtomicU32::new(1));
    let program_size = size.clone();
    let app = app(&cloud, &state, move |cx| {
        let size = program_size.load(std::sync::atomic::Ordering::SeqCst);
        async move {
            cx.add(Widget::new("Main").size(size));
            Ok(())
        }
    });
    app.deploy(&options()).await.unwrap();

    size.store(2, std::sync::atomic::Ordering::SeqCst);
    cloud.fail(&["Main"]);
    app.deploy(&options()).await.unwrap_err();
    let rows = app.resources(&options()).await.unwrap();
    assert_eq!(rows[0].status, Status::Updating);
    assert_eq!(
        rows[0].props["size"], 1,
        "state keeps the last good props during an update"
    );

    // Back to the original props: state says size 1, but the cloud may be
    // half-updated, so the engine must reconcile again.
    size.store(1, std::sync::atomic::Ordering::SeqCst);
    cloud.fail(&[]);
    cloud.clear_log();
    assert_eq!(
        app.plan(&options())
            .await
            .unwrap()
            .change("Main")
            .unwrap()
            .action,
        Action::Update
    );
    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["observe Main"]);
    assert_eq!(
        app.resources(&options()).await.unwrap()[0].status,
        Status::Created
    );
}

#[tokio::test]
async fn retained_resources_are_forgotten_but_stay_in_the_cloud() {
    let (cloud, state) = setup();
    let declared = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let program_declared = declared.clone();
    let app = app(&cloud, &state, move |cx| {
        let declared = program_declared.load(std::sync::atomic::Ordering::SeqCst);
        async move {
            if declared {
                cx.add(Widget::new("Precious").retain());
            }
            Ok(())
        }
    });
    app.deploy(&options()).await.unwrap();
    cloud.clear_log();

    declared.store(false, std::sync::atomic::Ordering::SeqCst);
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Precious").unwrap().action, Action::Forget);
    let deployment = app.deploy(&options()).await.unwrap();

    assert_eq!(deployment.action("Precious"), Some(Action::Forget));
    assert!(cloud.log().is_empty());
    assert_eq!(cloud.names().len(), 1);
    assert!(app.resources(&options()).await.unwrap().is_empty());
}

#[tokio::test]
async fn declaring_the_same_resource_twice_registers_it_once() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let shared = || Widget::new("Shared").size(2u32);
        let first = cx.add(shared());
        let second = cx.add(shared());
        Ok(outputs! { first: first.name, second: second.name })
    });
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 1);
    assert_eq!(
        deployment.output::<String>("first").unwrap(),
        deployment.output::<String>("second").unwrap()
    );
}

#[tokio::test]
async fn declaring_one_id_with_different_props_is_an_error() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Clash").size(1u32));
        cx.add(Widget::new("Clash").size(2u32));
        Ok(())
    });
    let error = app.plan(&options()).await.unwrap_err().to_string();
    assert!(
        error.contains("declared twice with different props"),
        "{error}"
    );
    assert!(cloud.names().is_empty());
}

#[tokio::test]
async fn namespaces_keep_equal_ids_apart() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.scope("billing").add(Widget::new("Store"));
        cx.scope("search").add(Widget::new("Store"));
        Ok(())
    });
    app.deploy(&options()).await.unwrap();
    let mut rows: Vec<String> = app
        .resources(&options())
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.fqn)
        .collect();
    rows.sort();
    assert_eq!(rows, ["billing/Store", "search/Store"]);
    assert_eq!(cloud.names().len(), 2);
}

#[tokio::test]
async fn an_existing_foreign_resource_is_refused_unless_adopted() {
    let (cloud, state) = setup();
    cloud.insert_foreign("legacy-widget");
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Legacy").name("legacy-widget").size(9u32));
        Ok(())
    });

    let error = app.deploy(&options()).await.unwrap_err().to_string();
    assert!(error.contains("--adopt"), "{error}");
    assert_eq!(
        cloud.get("legacy-widget").unwrap().size,
        1,
        "a refused resource is untouched"
    );
    assert!(app.resources(&options()).await.unwrap().is_empty());

    let adopt = Options {
        adopt: true,
        ..options()
    };
    app.deploy(&adopt).await.unwrap();
    let adopted = cloud.get("legacy-widget").unwrap();
    assert_eq!(adopted.size, 9);
    assert_eq!(adopted.owner.as_deref(), Some("test"));
}

#[tokio::test]
async fn a_resource_whose_state_write_was_lost_is_found_again_not_duplicated() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Named").name("fixed-name"));
        Ok(())
    });
    app.deploy(&options()).await.unwrap();

    // Same cloud, empty state: as if the state write had been lost.
    let fresh = Arc::new(MemoryState::new());
    let again = common::app(&cloud, &fresh, |cx| async move {
        cx.add(Widget::new("Named").name("fixed-name"));
        Ok(())
    });
    cloud.clear_log();
    again.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["observe Named"]);
    assert_eq!(cloud.names(), ["fixed-name"]);
}

#[tokio::test]
async fn a_secret_reaches_the_provider_but_never_the_plan_or_the_state() {
    let (cloud, state) = setup();
    let token = Arc::new(std::sync::Mutex::new("first-token".to_string()));
    let program_token = token.clone();
    let app = app(&cloud, &state, move |cx| {
        let token = program_token.lock().unwrap().clone();
        async move {
            let widget = cx.add(Widget::new("Main").token(Secret::new(token.clone())));
            Ok(outputs! { name: widget.name, token: Secret::new(token) })
        }
    });
    let deployment = app.deploy(&options()).await.unwrap();
    let name: String = deployment.output("name").unwrap();
    assert_eq!(
        cloud.get(&name).unwrap().token.as_deref(),
        Some("first-token"),
        "the provider gets the value"
    );
    let recorded = everything_recorded(&app).await;
    assert!(
        !recorded.contains("first-token"),
        "state holds a secret: {recorded}"
    );
    assert!(recorded.contains("$spelter.sealed"), "{recorded}");

    // Unchanged, the secret is recognized from its fingerprint alone.
    cloud.clear_log();
    assert!(app.plan(&options()).await.unwrap().is_noop());
    app.deploy(&options()).await.unwrap();
    assert!(cloud.log().is_empty(), "{:?}", cloud.log());

    // Changed, it is an update that shows that it changed and not what to.
    *token.lock().unwrap() = "second-token".to_string();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.to_string(),
        "Plan: 1 to update\n\n~ Main (Test.Widget)\n    ~ token: \"<secret>\" → \"<secret>\"\n"
    );
    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["rotate Main", "update Main"]);
    assert_eq!(
        cloud.get(&name).unwrap().token.as_deref(),
        Some("second-token")
    );
    let recorded = everything_recorded(&app).await;
    assert!(
        !recorded.contains("first-token") && !recorded.contains("second-token"),
        "state holds a secret: {recorded}"
    );
    assert_eq!(
        format!("{:?}", Secret::new("x".to_string())),
        "Secret(<redacted>)"
    );
}

#[tokio::test]
async fn a_resource_in_state_whose_provider_left_the_stack_is_reported_not_ignored() {
    let (cloud, state) = setup();
    let with_provider = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Main"));
        Ok(())
    });
    with_provider.deploy(&options()).await.unwrap();

    // The same state, opened by a stack that no longer has the provider.
    // (Declaring a widget on it would not compile; see tests/ui.)
    let without = Stack::new("test")
        .state(state.clone())
        .program(|_cx| async move { Ok(()) });
    let error = without.deploy(&options()).await.unwrap_err().to_string();
    assert!(
        error.contains("state holds a Test.Widget, but none of this stack's providers manages"),
        "{error}"
    );
    assert_eq!(cloud.names().len(), 1, "nothing was deleted");
}

#[tokio::test]
async fn the_plan_reads_like_the_documentation() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Main").size(3u32));
        Ok(())
    });
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.to_string(),
        "Plan: 1 to create\n\n+ Main (Test.Widget)\n"
    );
    app.deploy(&options()).await.unwrap();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.to_string(),
        "Plan: no changes\n\n• Main (Test.Widget)\n"
    );
}

#[tokio::test]
async fn local_state_round_trips_through_the_disk() {
    use spelter::{LocalState, StateStore};

    let directory = std::env::temp_dir().join(format!("spelter-state-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let cloud = Cloud::default();
    let app = Stack::new("test")
        .providers(cloud.clone())
        .state(LocalState::new(&directory))
        .program(|cx| async move {
            let widget = cx.scope("nested").add(Widget::new("Main").size(4u32));
            Ok(outputs! { name: widget.name })
        });
    app.deploy(&options()).await.unwrap();

    let path = directory.join("test/unit/resources/nested__Main.json");
    assert!(path.exists(), "expected a state file at {}", path.display());
    let store = LocalState::new(&directory);
    let rows = store.list("test", "unit").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].fqn, "nested/Main");
    assert_eq!(rows[0].props["size"], 4);
    assert!(app.plan(&options()).await.unwrap().is_noop());

    app.destroy(&options()).await.unwrap();
    assert!(store.list("test", "unit").await.unwrap().is_empty());
    assert!(!path.exists());
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Everything a stage has in state, as text: resource records and outputs.
async fn everything_recorded(app: &spelter::App<Cloud>) -> String {
    let rows = app.resources(&options()).await.unwrap();
    let outputs = app.outputs(&options()).await.unwrap();
    format!(
        "{} {}",
        spelter::serde_json::to_string(&rows).unwrap(),
        spelter::serde_json::to_string(&outputs).unwrap()
    )
}
