mod common;

use common::{World, document, document_with, widget};
use futures::executor::block_on;
use serde_json::json;
use spelter_core::{
    Apply, BoxFuture, Data, Delete, Document, Observe, Observed, PlanRequest, Planned, Result,
    StateStore, Tree,
};
use spelter_engine::{ApproveAll, ApprovePlanned, SavedPlan};

#[test]
fn a_plan_made_before_another_deploy_does_not_write_its_older_outputs() {
    let world = World::new();
    let app = |name| document_with(json!([]), json!({"name": name}));
    world.deploy(&app("initial")).unwrap();
    let plan = world.plan(&app("old")).unwrap();
    world.deploy(&app("new")).unwrap();
    let error = block_on(world.engine().apply(plan, &ApproveAll))
        .map(|_| ())
        .unwrap_err();
    assert!(error.to_string().contains("plan again"), "{error}");
    let outputs = block_on(world.state.outputs("test", "unit")).unwrap();
    assert_eq!(outputs.unwrap().as_plain().unwrap()["name"], "new");
}

#[test]
fn a_stage_that_holds_only_outputs_is_told_of_its_first_key() {
    let mut world = World::new();
    let app = document_with(json!([]), json!({"name": "published"}));
    world.deploy(&app).unwrap();
    world.runtime = world.runtime.state_key([7; 32]);
    let plan = world.plan(&app).unwrap();
    assert!(plan.first_key && !plan.is_noop());
    world.destroy("absent").unwrap();
    assert_eq!(block_on(world.state.stages("test")).unwrap(), ["unit"]);
}

#[test]
fn a_saved_plan_that_sets_a_prop_to_null_reads_back_and_applies() {
    let world = World::new();
    let app = |other| {
        document(json!([widget(
            "Widget",
            json!({"name": "main", "other": other})
        )]))
    };
    world.deploy(&app(json!("something"))).unwrap();
    let engine = world.engine();
    let (_, saved) = block_on(engine.save(&Document::read(&app(json!(null))).unwrap())).unwrap();
    let read = SavedPlan::read(serde_json::to_value(&saved).unwrap()).unwrap();
    assert_eq!(read.render(false), saved.render(false));
    block_on(engine.apply_saved(&read, read.digest(), false)).unwrap();
}

struct Null;

impl spelter_core::Provider for Null {
    fn observation(&self) -> spelter_core::Observation {
        spelter_core::Observation::StateOnly
    }
    fn observe<'a>(&'a self, _: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        Box::pin(async { Ok(None) })
    }
    fn plan<'a>(&'a self, _: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        Box::pin(async { Ok(Planned::new(spelter_core::Effect::None, Tree::Null)) })
    }
    fn apply<'a>(&'a self, _: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async { Ok(Tree::Null) })
    }
    fn delete<'a>(&'a self, _: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

#[test]
fn a_provider_that_reports_nothing_leaves_a_row_the_next_plan_reads() {
    let mut world = World::new();
    world
        .providers
        .insert("Test.Null", None, std::sync::Arc::new(Null));
    let root = tempfile::tempdir().unwrap();
    let state = spelter_engine::LocalState::new(root.path());
    let mut engine = world.engine();
    engine.state = &state;
    let unit = document(json!([{"id": "Unit", "type": "Test.Null", "props": {}}]));
    let unit = Document::read(&unit).unwrap();
    block_on(engine.deploy(&unit, &ApproveAll)).unwrap();
    assert!(block_on(engine.plan(&unit)).unwrap().is_noop());
}

#[test]
fn a_deletion_stops_when_what_it_takes_changed_after_the_plan() {
    for case in ["holder", "data", "own data", "another owner"] {
        let world = World::new();
        let held = widget("Box", json!({"name": "box", "container": true}));
        world.deploy(&document(json!([held]))).unwrap();
        world.cloud.insert_foreign("box/item");
        world.cloud.insert_foreign("stays");
        let plan = world.plan(&document(json!([]))).unwrap();
        {
            let mut cloud = world.cloud.state();
            match case {
                "holder" => drop(cloud.held.insert("box/item".into(), "stack other".into())),
                "data" => cloud.widgets.get_mut("box/item").unwrap().holds = Some("data".into()),
                "own data" => drop(cloud.own_loss.insert("box".into(), "data".into())),
                _ => cloud.widgets.get_mut("box/item").unwrap().with = vec!["stays".into()],
            }
        }
        let error = block_on(world.engine().apply(plan, &ApprovePlanned))
            .map(|_| ())
            .unwrap_err();
        assert!(error.to_string().contains("Plan again"), "{case}: {error}");
        assert!(world.cloud.get("box/item").is_some(), "{case}");
    }
}

#[test]
fn a_replacement_written_beside_the_old_object_names_what_its_write_takes() {
    for adopt in [true, false] {
        let mut world = World::new();
        let app = |name| document(json!([widget("Scaler", json!({"name": name}))]));
        world.deploy(&app("old")).unwrap();
        world.options.adopt = adopt;
        if adopt {
            world.cloud.insert_foreign("new");
        }
        world.cloud.insert_foreign("disk");
        let taken = vec!["disk".into()];
        world.cloud.state().takes.insert("new".into(), taken);
        let plan = world.plan(&app("new")).unwrap();
        assert!(plan.to_string().contains("disk"), "{plan}");
        world.deploy_with(&app("new"), &ApprovePlanned).unwrap();
        assert!(world.cloud.get("disk").is_none());
    }
}

#[test]
fn a_partial_deploy_does_not_take_a_protected_resource_it_leaves_out() {
    let mut world = World::new();
    let cloud = std::sync::Arc::new(world.cloud.clone());
    world
        .providers
        .insert("Test.Disk", Some("test-cloud"), cloud);
    let app = |size| {
        document(json!([
            widget("Set", json!({"name": "set", "size": size})),
            {"id": "Disk", "type": "Test.Disk", "protect": true, "props": {"name": "disk"}}
        ]))
    };
    world.deploy(&app(2)).unwrap();
    let taken = vec!["disk".into()];
    world.cloud.state().takes.insert("set".into(), taken);
    let mut next = Document::read(&app(1)).unwrap();
    let only = ["Set".to_owned()];
    world.options.selection = spelter_engine::Selection::project(&mut next, &only, &[]).unwrap();
    let error = block_on(world.engine().plan(&next)).unwrap_err();
    assert!(
        error.to_string().contains("keeps that object as Disk"),
        "{error}"
    );
}

#[test]
fn an_output_that_changes_only_its_sign_is_saved_and_fails_an_older_plan() {
    let w = World::new();
    let app = |n: f64| document_with(json!([]), json!({"value": n}));
    w.deploy(&app(0.0)).unwrap();
    let old = w.plan(&app(7.0)).unwrap();
    w.deploy(&app(-0.0)).unwrap();
    let stored = block_on(w.state.outputs("test", "unit")).unwrap().unwrap();
    assert_eq!(stored.as_plain().unwrap()["value"].to_string(), "-0.0");
    let error = block_on(w.engine().apply(old, &ApproveAll)).unwrap_err();
    assert!(error.to_string().contains("state has changed"), "{error}");
}
