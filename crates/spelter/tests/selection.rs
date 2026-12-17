mod common;

use common::{Cloud, Widget, app, options};
use spelter::prelude::*;
use spelter::serde_json::to_value;
use spelter::{Action, MemoryState, SavedPlan};

fn services(cloud: &Cloud, state: &MemoryState, size: u32) -> spelter::App {
    app(cloud, state, move |cx| async move {
        let data = cx.add(Widget::new("Data").name("storage").size(size));
        let api = cx
            .scope("Web")
            .add(Widget::new("Api").name("server").size(&data.size));
        cx.scope("Web")
            .add(Widget::new("Logs").name("web-logs").size(size));
        cx.scope("Jobs")
            .add(Widget::new("Logs").name("jobs-logs").size(size));
        Ok(outputs! { capacity: api.size })
    })
}

#[tokio::test]
async fn selection_closes_over_dependencies_and_preserves_every_other_row_and_output() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let site = services(&cloud, &state, 1);
    site.deploy(&options()).await.unwrap();
    let before = site.outputs(&options()).await.unwrap();
    let prior = site.resources(&options()).await.unwrap();
    cloud.clear_log();
    let site = services(&cloud, &state, 2);
    let scope = options().include("Web/**").exclude("Web/Logs");
    let plan = site.plan(&scope).await.unwrap();
    assert!(plan.is_partial());
    assert_eq!(to_value(&plan).unwrap()["partial"], true);
    assert_eq!(
        plan.changes
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        ["Data", "Web/Api"]
    );
    assert!(plan.to_string().contains("Partial"));
    let done = site.deploy(&scope).await.unwrap();
    assert_eq!(done.action("Web/Api"), Some(Action::Update));
    assert!(done.output::<u32>("capacity").is_err());
    assert_eq!(cloud.log(), ["update Data", "update Web/Api"]);
    assert_eq!(site.outputs(&options()).await.unwrap(), before);
    let after = site.resources(&options()).await.unwrap();
    for row in prior.iter().filter(|row| row.id().ends_with("/Logs")) {
        assert!(after.contains(row));
    }
    assert_eq!(
        site.deploy(&options())
            .await
            .unwrap()
            .output::<u32>("capacity")
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn invalid_filters_do_not_observe_build_or_change_anything() {
    let cloud = Cloud::default();
    let site = services(&cloud, &MemoryState::new(), 1);
    for (scope, hint) in [
        (options().include("Logs"), "Jobs/Logs"),
        (options().include("Gone"), "Gone"),
        (options().include("  "), "empty"),
        (options().include("!Web/Api"), "--exclude"),
        (options().exclude("**"), "empty"),
        (options().include("Api").exclude("Data"), "Web/Api -> Data"),
        (options().include("Api").exclude("Ghost"), "Ghost"),
        (options().include("["), "pattern"),
    ] {
        let Err(error) = site.deploy(&scope).await else {
            panic!("accepted {scope:?}")
        };
        assert!(error.to_string().contains(hint), "{error}");
    }
    assert!(site.destroy(&options().include("Data")).await.is_err());
    assert!(site.drift(&options().exclude("Data")).await.is_err());
    assert!(cloud.0.lock().unwrap().observations.is_empty());
    assert!(cloud.log().is_empty());
}

#[tokio::test]
async fn a_saved_selection_can_resume_without_picking_up_or_removing_unselected_work() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let site = services(&cloud, &state, 1);
    site.deploy(&options()).await.unwrap();
    let prior = site.resources(&options()).await.unwrap();
    let before = site.outputs(&options()).await.unwrap();
    cloud.clear_log();
    let site = services(&cloud, &state, 3);
    let (_, saved) = site.save_plan(&options().include("Api")).await.unwrap();
    let saved = SavedPlan::read(to_value(saved).unwrap()).unwrap();
    assert!(saved.is_partial());
    assert_eq!(saved.graph().unwrap().nodes.len(), 2);
    assert_eq!(saved.changes().len(), 2);
    assert!(saved.document().unwrap().outputs.is_empty());
    cloud.fail(&["Web/Api"]);
    assert!(
        site.apply_saved(&saved, saved.digest(), false)
            .await
            .is_err()
    );
    cloud.fail(&[]);
    let (_, receipt) = site
        .apply_saved(&saved, saved.digest(), false)
        .await
        .unwrap();
    saved.verify_receipt(&receipt).unwrap();
    assert_eq!(receipt.effects.len(), 1);
    assert_eq!(receipt.effects[0].id, "Web/Api");
    assert_eq!(site.outputs(&options()).await.unwrap(), before);
    let after = site.resources(&options()).await.unwrap();
    for row in prior.iter().filter(|row| row.id().ends_with("/Logs")) {
        assert!(after.contains(row));
    }
}

#[tokio::test]
async fn changes_cannot_break_declared_or_historical_consumers_outside_the_selection() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let stack = |region: &'static str, user: bool, linked: bool| {
        app(&cloud, &state, move |cx| async move {
            let base = cx.add(Widget::new("Base").region(region));
            let api = if linked {
                cx.add(Widget::new("Api").label(&base.name))
            } else {
                cx.add(Widget::new("Api"))
            };
            if user {
                cx.add(Widget::new("Consumer").label(&api.name));
            }
            Ok(())
        })
    };
    stack("eu", true, true).deploy(&options()).await.unwrap();
    cloud.clear_log();
    let subset = options().include("Base").include("Api");
    for site in [
        stack("us", true, true),
        stack("us", false, true),
        stack("eu", false, false),
    ] {
        let error = site.plan(&subset).await.unwrap_err();
        assert!(error.to_string().contains("Consumer"), "{error}");
        assert!(site.deploy(&subset).await.is_err());
        assert!(site.save_plan(&subset).await.is_err());
    }
    assert!(cloud.log().is_empty());
    let site = stack("us", true, true);
    let done = site.deploy(&options().include("Consumer")).await.unwrap();
    assert_eq!(done.action("Base"), Some(Action::Replace));
}

#[tokio::test]
async fn partial_deploy_preserves_orphans_and_skips_unselected_builds_and_exports() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    services(&cloud, &state, 1)
        .deploy(&options())
        .await
        .unwrap();
    cloud.clear_log();
    let site = app(&cloud, &state, |cx| async move {
        let unused = Output::<String>::compute(|| async { panic!("unselected build ran") });
        cx.add(Widget::new("Data").name("storage").size(3_u32));
        cx.add(Widget::new("Expensive").label(&unused));
        Ok(outputs! { unreachable: unused })
    });
    let options = options().include("Data");
    let (_, saved) = site.save_plan(&options).await.unwrap();
    site.apply_saved(&saved, saved.digest(), false)
        .await
        .unwrap();
    assert_eq!(cloud.log(), ["update Data"]);
    assert_eq!(cloud.names().len(), 4);
    assert!(site.plan(&options).await.unwrap().is_noop());
}

#[tokio::test]
async fn omitted_owners_keep_their_claims_even_if_their_client_is_missing() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    Stack::new("test")
        .provide_as("old", cloud.clone())
        .state(state.clone())
        .program(|cx| async move {
            cx.add(Widget::new("Old").name("owned").provider("old"));
            Ok(())
        })
        .deploy(&options())
        .await
        .unwrap();
    cloud.clear_log();
    for has_client in [true, false] {
        let stack = Stack::new("test")
            .provide(cloud.clone())
            .state(state.clone());
        let stack = if has_client {
            stack.provide_as("old", cloud.clone())
        } else {
            stack
        };
        let next = stack.program(|cx| async move {
            cx.add(Widget::new("New").name("owned").adopt());
            Ok(())
        });
        let error = next.deploy(&options().include("New")).await.unwrap_err();
        assert!(error.to_string().contains("Old"), "{error}");
        assert!(cloud.log().is_empty());
        assert_eq!(next.resources(&options()).await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn a_selection_cannot_reuse_the_source_of_an_omitted_rename() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Old").name("original"));
        Ok(())
    })
    .deploy(&options())
    .await
    .unwrap();
    let next = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("New").renamed_from("Old").name("original"));
        cx.add(Widget::new("Old").name("replacement"));
        Ok(())
    });
    let prior = next.resources(&options()).await.unwrap();
    cloud.clear_log();
    for id in ["Old", "New"] {
        let error = next.deploy(&options().include(id)).await.unwrap_err();
        assert!(error.to_string().contains("rename"), "{error}");
        assert!(cloud.log().is_empty());
        assert_eq!(next.resources(&options()).await.unwrap(), prior);
    }
    next.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names(), ["original", "replacement"]);
}

#[tokio::test]
async fn partial_deploy_does_not_finish_someone_elses_cleanup() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let stack = |name: &'static str| {
        app(&cloud, &state, move |cx| async move {
            cx.add(Widget::new("Move").name(name));
            Ok(())
        })
    };
    stack("first").deploy(&options()).await.unwrap();
    cloud.0.lock().unwrap().refuse_delete = true;
    assert!(stack("second").deploy(&options()).await.is_err());
    cloud.0.lock().unwrap().refuse_delete = false;
    let before = stack("second")
        .resources(&options())
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(before.retired().len(), 1);
    let next = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Other").name("third"));
        Ok(())
    });
    cloud.clear_log();
    let (_, saved) = next.save_plan(&options().include("Other")).await.unwrap();
    next.apply_saved(&saved, saved.digest(), false)
        .await
        .unwrap();
    assert!(next.resources(&options()).await.unwrap().contains(&before));
    assert_eq!(cloud.log(), ["create Other"]);
    assert_eq!(cloud.names(), ["first", "second", "third"]);
}

#[tokio::test]
async fn a_new_or_a_legacy_dependency_blocks_a_selected_replacement() {
    use spelter::StateStore;
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let stack = |region: &'static str, user: bool| {
        app(&cloud, &state, move |cx| async move {
            let base = cx.add(Widget::new("Base").region(region));
            if user {
                cx.add(Widget::new("Api").label(&base.name));
            }
            Ok(())
        })
    };
    stack("eu", false).deploy(&options()).await.unwrap();
    cloud.clear_log();
    let scope = options().include("Base");
    let err = stack("us", true).save_plan(&scope).await.unwrap_err();
    assert!(err.to_string().contains("Api"), "{err}");
    assert!(cloud.log().is_empty());
    let first = stack("eu", true);
    first.deploy(&options()).await.unwrap();
    let row = first
        .resources(&options())
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id() == "Api")
        .unwrap();
    let row = spelter_core::step(
        Some(&row),
        spelter_core::Transition::Record {
            recorded: row.recorded(),
            inputs: row.current().inputs().clone(),
            upstream: Vec::new(),
            retain: row.retain(),
            protect: row.protect(),
        },
    )
    .unwrap()
    .unwrap();
    state
        .put(
            state.lock("test", "unit").await.unwrap().token(),
            "test",
            "unit",
            &row,
        )
        .await
        .unwrap();
    cloud.clear_log();
    let err = stack("us", false).deploy(&scope).await.unwrap_err();
    assert!(err.to_string().contains("Api"), "{err}");
    assert!(cloud.log().is_empty());
}
