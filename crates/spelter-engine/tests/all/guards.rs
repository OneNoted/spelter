use crate::common;

use common::{Meanwhile, World, document, reference, widget};
use futures::executor::block_on;
use serde_json::json;
use spelter_core::Document;
use spelter_engine::{ApproveAll, Plan, Selection, StateStore};

#[test]
fn grant_from_null_allow_saves() {
    let world = World::new();
    let with_allow = |allow: Option<serde_json::Value>| {
        let mut given = json!({"capability": "Test.Call", "on": ["Other"]});
        if let Some(allow) = allow {
            given["allow"] = allow;
        }
        document(json!([
            widget("Other", json!({"name": "other"})),
            {"id": "User", "type": "Test.Widget", "props": {"name": "user"}, "given": {"peer": given}},
        ]))
    };
    world.deploy(&with_allow(None)).unwrap();
    let next = Document::read(&with_allow(Some(json!(["read"])))).unwrap();
    let saved = block_on(world.engine().save(&next));
    assert!(saved.is_ok(), "{}", saved.err().unwrap());
}

#[test]
fn update_target_gone_before_write() {
    let world = World::new();
    world
        .deploy(&document(json!([widget(
            "W",
            json!({"name": "w", "size": 1})
        )])))
        .unwrap();
    let gone = Meanwhile(
        |_: &Plan| drop(world.cloud.state().widgets.remove("w")),
        true,
    );
    let error = world
        .deploy_with(
            &document(json!([widget("W", json!({"name": "w", "size": 2}))])),
            &gone,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("lost its target"), "{error}");
    assert!(world.cloud.get("w").is_none());
}

#[test]
fn late_replacement_in_partial_deploy() {
    let world = World::new();
    let doc = |name: &str| {
        document(json!([
            widget("P", json!({"name": name, "unknown": true})),
            widget(
                "C",
                json!({"name": {"$concat": ["c-", reference("P", "name")]}})
            ),
            widget("U", json!({"name": "u"})),
        ]))
    };
    world.deploy(&doc("p1")).unwrap();
    let mut partial = Document::read(&doc("p2")).unwrap();
    let selection =
        Selection::project(&mut partial, &["P".to_owned(), "C".to_owned()], &[]).unwrap();
    let mut engine = world.engine();
    engine.options.selection = selection;
    let result = block_on(engine.deploy(&partial, &ApproveAll));
    let error = result.unwrap_err().to_string();
    assert!(error.contains("late replacement"), "{error}");
}

struct NullAccess(common::Cloud);

impl spelter_core::Provider for NullAccess {
    fn describe(&self, _: &spelter_core::Inspection<'_>) -> spelter_core::Description {
        spelter_core::Description {
            access: Some(serde_json::Value::Null),
            ..Default::default()
        }
    }
    fn physical_key(
        &self,
        identity: spelter_core::Identity<'_>,
        props: &spelter_core::Sealed,
    ) -> spelter_core::Result<String> {
        self.0.physical_key(identity, props)
    }
    fn observe<'a>(
        &'a self,
        request: spelter_core::Observe<'a>,
    ) -> spelter_core::BoxFuture<'a, spelter_core::Result<Option<spelter_core::Observed>>> {
        self.0.observe(request)
    }
    fn plan<'a>(
        &'a self,
        request: spelter_core::PlanRequest<'a>,
    ) -> spelter_core::BoxFuture<'a, spelter_core::Result<spelter_core::Planned>> {
        self.0.plan(request)
    }
    fn apply<'a>(
        &'a self,
        request: spelter_core::Apply<'a>,
    ) -> spelter_core::BoxFuture<'a, spelter_core::Result<spelter_core::Data>> {
        self.0.apply(request)
    }
    fn delete<'a>(
        &'a self,
        request: spelter_core::Delete<'a>,
    ) -> spelter_core::BoxFuture<'a, spelter_core::Result<()>> {
        self.0.delete(request)
    }
}

#[test]
fn unreported_access_as_null_applies_a_saved_plan() {
    let mut world = World::new();
    world.providers.insert(
        "Test.Null",
        Some("test-cloud"),
        std::sync::Arc::new(NullAccess(world.cloud.clone())),
    );
    let doc = |size: u64| {
        document(json!([{"id": "N", "type": "Test.Null", "props": {"name": "n", "size": size}}]))
    };
    world.deploy(&doc(1)).unwrap();
    let (_, saved) = block_on(world.engine().save(&Document::read(&doc(2)).unwrap())).unwrap();
    let saved = spelter_engine::SavedPlan::read(serde_json::to_value(&saved).unwrap()).unwrap();
    let applied = block_on(world.engine().apply_saved(&saved, saved.digest(), false));
    assert!(applied.is_ok(), "{}", applied.err().unwrap());
}

#[test]
fn destroying_a_plain_stage_with_a_key_source() {
    use spelter_core::StateStore;
    let mut world = World::new();
    world
        .deploy(&document(json!([widget("W", json!({"name": "w"}))])))
        .unwrap();
    world.runtime = world.runtime.clone().state_key([7; 32]);
    let mut engine = world.engine();
    engine.options.destroying = true;
    let plan = block_on(engine.plan(&Document::read(&document(json!([]))).unwrap())).unwrap();
    let text = plan.to_string();
    world.destroy("unit").unwrap();
    let key = block_on(world.state.wrapped_key("test", "unit")).unwrap();
    let stages = block_on(world.state.stages("test")).unwrap();
    assert!(
        key.is_none() && stages.is_empty(),
        "plan said:\n{text}\nkey left: {}, stages: {stages:?}",
        key.is_some()
    );
}

#[test]
fn retained_delete_first_replacement_keeps_the_old_object() {
    let world = World::new();
    let doc = |name: &str| {
        let mut w = widget("W", json!({"name": name}));
        w["retain"] = json!(true);
        document(json!([w]))
    };
    world.deploy(&doc("old")).unwrap();
    world.cloud.state().delete_first = true;
    world.deploy(&doc("new")).unwrap();
    assert!(world.cloud.get("old").is_some(), "{:?}", world.cloud.log());
    assert!(world.cloud.get("new").is_some());
}

#[test]
fn a_reviewed_row_that_disappears_stops_the_saved_apply() {
    let world = World::new();
    let app = |size: u32| {
        document(json!([widget(
            "Kept",
            json!({"name": "kept", "size": size})
        )]))
    };
    world.deploy(&app(1)).unwrap();
    let next = Document::read(&app(2)).unwrap();
    let (_, saved) = block_on(world.engine().save(&next)).unwrap();
    let writer = block_on(world.state.lock("test", "unit")).unwrap();
    block_on(writer.remove("Kept")).unwrap();
    drop(writer);
    let applied = block_on(world.engine().apply_saved(&saved, saved.digest(), false));
    assert!(applied.is_err());
    assert_eq!(world.cloud.get("kept").unwrap().size, 1);
    assert!(world.row("Kept").is_none());
}

#[test]
fn an_unconfirmed_generation_another_holds_is_left_alone_by_every_run() {
    for saved in [false, true] {
        let world = World::new();
        world.cloud.fail(&["X"]);
        assert!(
            world
                .deploy(&document(json!([widget("X", json!({"name": "x"}))])))
                .is_err()
        );
        world.cloud.fail(&[]);
        world.cloud.insert_foreign("x");
        let empty = document(json!([]));
        if saved {
            let review = block_on(world.engine().save(&Document::read(&empty).unwrap()));
            let (_, plan) = review.unwrap();
            let engine = world.engine();
            let (_, receipt) = block_on(engine.apply_saved(&plan, plan.digest(), false)).unwrap();
            assert!(receipt.requested.is_empty() && receipt.effects.is_empty());
        } else {
            world.deploy(&empty).unwrap();
        }
        assert!(world.row("X").is_none(), "saved {saved}");
        assert!(world.cloud.get("x").is_some(), "saved {saved}");
    }
}
