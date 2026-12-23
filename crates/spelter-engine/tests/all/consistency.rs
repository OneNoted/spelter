use crate::common;

use common::{Meanwhile, World, document, document_with, reference, widget};
use futures::executor::block_on;
use serde_json::{Value, json};
use spelter_core::{
    Apply, BoxFuture, Data, Delete, Document, Observe, Observed, PlanRequest, Planned, Result,
    StateStore, Tree,
};
use spelter_engine::{ApproveAll, ApprovePlanned, Plan, SavedPlan};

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
        let changed = Meanwhile(
            |_: &Plan| {
                let mut cloud = world.cloud.state();
                match case {
                    "holder" => drop(cloud.held.insert("box/item".into(), "stack other".into())),
                    "data" => {
                        cloud.widgets.get_mut("box/item").unwrap().holds = Some("data".into())
                    }
                    "own data" => drop(cloud.own_loss.insert("box".into(), "data".into())),
                    _ => cloud.widgets.get_mut("box/item").unwrap().with = vec!["stays".into()],
                }
            },
            false,
        );
        let error = world
            .deploy_with(&document(json!([])), &changed)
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

fn stored(world: &World) -> Value {
    let outputs = block_on(world.state.outputs("test", "unit")).unwrap();
    outputs.unwrap().as_plain().unwrap()
}

fn applied(world: &World, saved: &SavedPlan) -> Result<()> {
    block_on(world.engine().apply_saved(saved, saved.digest(), false)).map(|_| ())
}

fn saved(world: &World, document: &Value) -> SavedPlan {
    block_on(world.engine().save(&Document::read(document).unwrap()))
        .unwrap()
        .1
}

#[test]
fn an_output_that_changes_only_its_sign_is_saved_and_stops_an_older_saved_plan() {
    let w = World::new();
    let app = |n: f64| document_with(json!([]), json!({"value": n}));
    w.deploy(&app(0.0)).unwrap();
    let older = saved(&w, &app(7.0));
    w.deploy(&app(-0.0)).unwrap();
    assert_eq!(stored(&w)["value"].to_string(), "-0.0");
    let error = applied(&w, &older).unwrap_err();
    assert!(error.to_string().contains("Plan again"), "{error}");
    assert_eq!(stored(&w)["value"].to_string(), "-0.0");
}

#[test]
fn a_plan_file_saved_by_another_build_says_to_plan_again() {
    let w = World::new();
    let file = serde_json::to_value(saved(&w, &document_with(json!([]), json!({})))).unwrap();
    let older = |executable: &str| {
        let mut older = file.clone();
        older["review"]["executable"] = json!(executable);
        older["review"].as_object_mut().unwrap().remove("outputs");
        SavedPlan::read(older).unwrap_err().to_string()
    };
    assert_eq!(
        older(&"0".repeat(64)),
        "this plan was saved by another build of this program. Plan again with this build"
    );
    let this = file["review"]["executable"].as_str().unwrap();
    assert!(!older(this).contains("another build"));
}

#[test]
fn a_saved_plan_made_before_another_deploy_does_not_write_its_older_outputs() {
    let w = World::new();
    let app = |name: &str| document_with(json!([]), json!({"name": name}));
    w.deploy(&app("initial")).unwrap();
    let older = saved(&w, &app("old"));
    w.deploy(&app("new")).unwrap();
    let error = applied(&w, &older).unwrap_err();
    assert!(error.to_string().contains("Plan again"), "{error}");
    assert_eq!(stored(&w)["name"], "new");
}

#[test]
fn a_finished_saved_plan_applied_again_leaves_newer_outputs() {
    let w = World::new();
    let app = |name: &str| document_with(json!([]), json!({"name": name}));
    let older = saved(&w, &app("old"));
    applied(&w, &older).unwrap();
    applied(&w, &older).unwrap();
    w.deploy(&app("new")).unwrap();
    let error = applied(&w, &older).unwrap_err();
    assert!(error.to_string().contains("Plan again"), "{error}");
    assert_eq!(stored(&w)["name"], "new");
}

#[test]
fn an_outputs_change_since_review_stops_a_saved_plan_before_any_write() {
    let w = World::new();
    let app = |size: u32, outputs: Value| {
        document_with(
            json!([widget("Box", json!({"name": "box", "size": size}))]),
            outputs,
        )
    };
    w.deploy(&app(1, json!({"size": "none"}))).unwrap();
    w.cloud.state().forecasts_stale = true;
    let older = saved(&w, &app(2, json!({"size": reference("Box", "size")})));
    w.deploy(&app(1, json!({"size": 1}))).unwrap();
    let rows = block_on(w.state.list("test", "unit")).unwrap();
    let error = applied(&w, &older).unwrap_err();
    assert_eq!(
        error.to_string(),
        "the stack outputs changed since review. Plan again"
    );
    assert_eq!(w.cloud.get("box").unwrap().size, 1);
    assert_eq!(block_on(w.state.list("test", "unit")).unwrap(), rows);
    assert_eq!(stored(&w)["size"], 1);
}

struct Counter(std::sync::Mutex<Vec<u64>>);

impl spelter_core::Provider for Counter {
    fn physical_key(
        &self,
        _: spelter_core::Identity<'_>,
        _: &spelter_core::Sealed,
    ) -> Result<String> {
        Ok("count".into())
    }
    fn observe<'a>(&'a self, _: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        let mut left = self.0.lock().unwrap();
        let n = if left.len() > 1 {
            left.remove(0)
        } else {
            left[0]
        };
        Box::pin(async move {
            Ok(Some(Observed {
                notes: Vec::new(),
                attrs: json!({ "n": n }),
                evidence: Default::default(),
            }))
        })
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
fn outputs_that_change_after_preflight_are_not_written_over_newer_ones() {
    let mut w = World::new();
    let counter = std::sync::Arc::new(Counter(std::sync::Mutex::new(vec![1, 2, 3, 3, 4])));
    w.providers.insert("Test.Counter", None, counter);
    let app = document_with(
        json!([{"id": "Count", "type": "Test.Counter", "lookup": true, "props": {}}]),
        json!({"n": reference("Count", "n")}),
    );
    let older = saved(&w, &app);
    applied(&w, &older).unwrap();
    assert_eq!(stored(&w)["n"], 3);
    let error = applied(&w, &older).unwrap_err();
    assert_eq!(
        error.to_string(),
        "the stack outputs changed since review. Plan again"
    );
    assert_eq!(stored(&w)["n"], 3);
}
