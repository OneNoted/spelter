use crate::common;
use common::{Meanwhile, World, document, reference, widget};
use serde_json::{Value, json};
use spelter_core::{Status, Step};
use std::sync::Mutex;

fn peer(id: &str, other: &str, field: &str, fail: bool) -> Value {
    json!({"id":id,"type":"Test.Func","props":{"fail":fail},
        "given":{"peer":{"capability":"Test.Call","on":[other],"wiring":reference(other,field),"allow":[]}}})
}

#[test]
fn every_peer_is_reserved_before_apply_and_reused_after_interruption() {
    let mut world = World::new();
    world.options.concurrency = 1;
    let app = |fail| {
        document(json!([
            peer("A", "B", "name", fail),
            peer("B", "A", "name", false),
            widget("Client", json!({"label":reference("B","name")}))
        ]))
    };
    world.plan(&app(true)).unwrap();
    assert!(world.rows("unit").is_empty());
    assert!(
        world
            .deploy(&app(true))
            .unwrap_err()
            .to_string()
            .contains("interrupted function")
    );
    assert!(world.row("Client").is_none());
    let a = world.row("A").unwrap();
    let b = world.row("B").unwrap();
    assert_eq!(a.status(), Status::Pending(Step::Create));
    let deployment = world.deploy(&app(false)).unwrap();
    assert_eq!(
        world.row("A").unwrap().current().instance(),
        a.current().instance()
    );
    assert_eq!(
        world.row("B").unwrap().current().instance(),
        b.current().instance()
    );
    for (id, other) in [("A", "B"), ("B", "A")] {
        assert_eq!(
            deployment.resources[id]["given"]["peer"]["wiring"],
            deployment.resources[other]["name"]
        );
    }
    assert!(world.plan(&app(false)).unwrap().is_noop());
    world.destroy("unit").unwrap();
    assert!(world.rows("unit").is_empty());
}

#[test]
fn the_first_protected_deploy_commits_both_reservations_with_the_key() {
    use futures::FutureExt;
    use spelter_core::{Document, MemoryState, StateArchive};
    use spelter_engine::{Event, Reporter};
    struct FirstCall<'a> {
        store: &'a MemoryState,
        snapshot: std::sync::OnceLock<StateArchive>,
    }
    impl Reporter for FirstCall<'_> {
        fn event(&self, event: Event<'_>) {
            if matches!(event, Event::Started { .. }) {
                self.snapshot.get_or_init(|| {
                    StateArchive::read(self.store, "test", "unit")
                        .now_or_never()
                        .unwrap()
                        .unwrap()
                });
            }
        }
    }
    let mut world = World::new();
    world
        .deploy(&common::document_with(
            json!([]),
            json!({"previous": "kept"}),
        ))
        .unwrap();
    let outputs = block_on(StateArchive::read(&world.state, "test", "unit"))
        .unwrap()
        .outputs;
    assert!(outputs.is_some());
    world.runtime = world.runtime.state_key([3; 32]);
    world.options.concurrency = 1;
    let cycle = |fail| {
        document(json!([
            peer("A", "B", "name", fail),
            peer("B", "A", "name", false)
        ]))
    };
    let first = FirstCall {
        store: &world.state,
        snapshot: Default::default(),
    };
    let mut engine = world.engine();
    engine.reporter = &first;
    let err =
        block_on(engine.deploy(&Document::read(&cycle(true)).unwrap(), &ApproveAll)).unwrap_err();
    assert!(err.to_string().contains("interrupted function"));
    let pending = first.snapshot.get().unwrap();
    assert!(pending.key.is_some());
    assert_eq!(pending.outputs, outputs);
    assert_eq!(pending.rows.len(), 2);
    world.deploy(&cycle(false)).unwrap();
    let live = block_on(StateArchive::read(&world.state, "test", "unit")).unwrap();
    assert_eq!(pending.key, live.key);
    for id in ["A", "B"] {
        assert_eq!(pending.rows[id].status(), Status::Pending(Step::Create));
        assert_eq!(
            pending.rows[id].current().instance(),
            live.rows[id].current().instance()
        );
    }
    assert!(world.plan(&cycle(false)).unwrap().is_noop());
}

#[test]
fn members_that_wait_for_each_other_are_named_before_any_write() {
    let world = World::new();
    let error = |a: &str, b: &str| {
        let doc = document(json!([peer("A", "B", a, false), peer("B", "A", b, false)]));
        world.deploy(&doc).unwrap_err().to_string()
    };
    assert_eq!(
        error("given", "given"),
        "these resources wait for each other, and none can be written first: A needs B.given, B needs A.given. One of them has to use only what is known beforehand instead: A.name, B.name"
    );
    assert!(world.rows("unit").is_empty());

    let mut bound = peer("A", "B", "name", false);
    bound["given"]["peer"]["wiring"] = json!("nothing of B");
    let doc = document(json!([bound, peer("B", "A", "given", false)]));
    let error = world.deploy(&doc).unwrap_err().to_string();
    assert!(
        error.contains("A is bound to B, B needs A.given"),
        "{error}"
    );
}

use futures::executor::block_on;
use spelter_core::{BoxFuture, Data, Result};
use spelter_engine::{
    Action, Apply, ApproveAll, Delete, Drift, Identity, Observe, Observed, Plan, PlanRequest,
    Planned, Provider,
};
use std::sync::Arc;

struct Node {
    cloud: common::Cloud,
    replaced_by_a_grant: bool,
    ties: bool,
}

impl Provider for Node {
    fn physical_key(&self, id: Identity<'_>, props: &spelter_core::Sealed) -> Result<String> {
        self.cloud.physical_key(id, props)
    }
    fn stable_identity(&self, id: Identity<'_>) -> Option<Value> {
        Some(json!({"name": id.physical_name()}))
    }
    fn ties(&self, by: &str) -> bool {
        self.ties && by == "Test.Node"
    }
    fn stand_in<'a>(
        &'a self,
        id: Identity<'a>,
        _: &'a spelter_core::Sealed,
    ) -> BoxFuture<'a, Result<()>> {
        self.cloud.state().log.push(format!("empty {}", id.id));
        Box::pin(async { Ok(()) })
    }
    fn observe<'a>(&'a self, req: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        self.cloud.observe(req)
    }
    fn plan<'a>(&'a self, req: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        Box::pin(async move {
            let grant = |d: &spelter_core::Difference| d.known && d.path.starts_with("given.");
            let replaced = self.replaced_by_a_grant && req.differences.iter().any(grant);
            let mut planned = self.cloud.plan(req).await?;
            if replaced {
                planned.effect = spelter_core::Effect::Replace {
                    delete_first: false,
                };
            }
            Ok(planned)
        })
    }
    fn apply<'a>(&'a self, req: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        self.cloud.apply(req)
    }
    fn delete<'a>(&'a self, req: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        self.cloud.delete(req)
    }
}

fn nodes() -> World {
    let mut world = World::new();
    world.providers.insert(
        "Test.Node",
        None,
        Arc::new(Node {
            cloud: world.cloud.clone(),
            replaced_by_a_grant: false,
            ties: false,
        }),
    );
    world
}

fn pair(region: &str) -> Value {
    let node = |name, other, region| {
        let mut value = peer(name, other, "name", false);
        value["type"] = json!("Test.Node");
        value["props"] = json!({"region": region});
        value
    };
    document(json!([node("B", "A", "eu"), node("A", "B", region)]))
}

#[test]
fn replacing_a_peer_rewires_the_cycle_and_reuses_the_reservation_after_failure() {
    for delete_first in [false, true] {
        let world = nodes();
        world.cloud.state().delete_first = delete_first;
        let old = world.deploy(&pair("eu")).unwrap();
        let old_name = old.resources["A"]["name"].as_str().unwrap();
        let next = pair("west");
        let plan = world.plan(&next).unwrap();
        assert_eq!(plan.changes[0].action, Action::Update);
        assert_eq!(plan.changes[1].action, Action::Replace);
        world.cloud.fail(&["A"]);
        assert!(world.deploy(&next).is_err());
        let pending = world.row("A").unwrap();
        assert_eq!(pending.status(), Status::Pending(Step::Replace));
        assert_eq!(world.cloud.get(old_name).is_none(), delete_first);
        world.cloud.fail(&[]);
        let deployed = world.deploy(&next).unwrap();
        assert_ne!(deployed.resources["A"]["name"], old_name);
        assert_eq!(deployed.resources["B"], old.resources["B"]);
        assert_eq!(
            world.row("A").unwrap().current().instance(),
            pending.current().instance()
        );
        assert_eq!(
            world.row("B").unwrap().current().inputs().given["peer"]
                .wiring
                .as_str(),
            deployed.resources["A"]["name"].as_str()
        );
        assert_eq!(world.cloud.names().len(), 2);
        assert!(world.cloud.get(old_name).is_none());
        assert!(world.plan(&next).unwrap().is_noop());
    }
}

fn occupy<'w>(
    world: &'w World,
    taken: &'w Mutex<String>,
) -> Meanwhile<impl Fn(&Plan) + Send + Sync + 'w> {
    Meanwhile(
        move |plan: &Plan| {
            let target = plan.change("A").unwrap().target.clone().unwrap();
            world.cloud.insert_foreign(&target);
            world.cloud.clear_log();
            *taken.lock().unwrap() = target;
        },
        true,
    )
}

#[test]
fn a_foreign_target_blocks_the_entire_cycle_before_writes() {
    for delete_first in [false, true] {
        let world = nodes();
        world.cloud.state().delete_first = delete_first;
        world.deploy(&pair("eu")).unwrap();
        let before = world.rows("unit");
        let taken = Mutex::new(String::new());
        assert!(
            world
                .deploy_with(&pair("west"), &occupy(&world, &taken))
                .is_err()
        );
        let target = taken.lock().unwrap().clone();
        assert!(world.cloud.log().is_empty());
        assert_eq!(world.rows("unit"), before);
        world.destroy("unit").unwrap();
        assert_eq!(world.cloud.names(), [target]);
    }
}

#[test]
fn a_transfer_of_the_retiring_peer_stops_the_whole_cycle_before_writes() {
    for delete_first in [false, true] {
        let world = nodes();
        world.cloud.state().delete_first = delete_first;
        let deployed = world.deploy(&pair("eu")).unwrap();
        let before = world.rows("unit");
        let plan = world.plan(&pair("west")).unwrap();
        let retiring = deployed.resources["A"]["name"].as_str().unwrap();
        let replacement = plan.change("A").unwrap();
        assert_ne!(replacement.target.as_deref(), Some(retiring));
        assert_eq!(replacement.removals[0].target.as_deref(), Some(retiring));
        let transferred = Meanwhile(
            |_: &Plan| {
                world.cloud.insert_foreign(retiring);
                world.cloud.clear_log();
            },
            true,
        );
        let error = world.deploy_with(&pair("west"), &transferred).unwrap_err();
        assert!(
            error.to_string().ends_with(
                "A no longer owns its object: something else holds it now, so it is not deleted. Give it back to A"
            ),
            "{error}"
        );
        assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
        assert_eq!(world.rows("unit"), before);
        assert!(world.cloud.get(retiring).unwrap().owner.is_none());
    }
}

#[test]
fn a_missing_member_of_a_deployed_cycle_can_be_repaired_without_the_program() {
    let world = nodes();
    let original = world.deploy(&pair("eu")).unwrap();
    let a = original.resources["A"]["name"].as_str().unwrap();
    let b = original.resources["B"]["name"].as_str().unwrap();
    world.cloud.state().widgets.remove(a);
    world.cloud.clear_log();
    let report = block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
    .unwrap();
    assert_eq!(report.resources["A"], Drift::Repaired);
    assert_eq!(report.resources["B"], Drift::Unchanged);
    assert_eq!(world.cloud.log(), ["create A"]);
    assert!(world.cloud.get(a).is_some());
    world.cloud.state().widgets.remove(a);
    world.cloud.state().widgets.remove(b);
    let repaired = block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
    .unwrap();
    assert!(repaired.resources.values().all(|d| *d == Drift::Repaired));
    assert!(world.plan(&pair("eu")).unwrap().is_noop());
}

#[test]
fn a_changed_member_of_a_deployed_cycle_is_the_only_one_repaired() {
    let world = nodes();
    let original = world.deploy(&pair("eu")).unwrap();
    let a = original.resources["A"]["name"].as_str().unwrap();
    let rows = world.rows("unit");
    world.cloud.state().widgets.get_mut(a).unwrap().size = 9;
    world.cloud.clear_log();
    let report = block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
    .unwrap();
    assert_eq!(report.resources["A"], Drift::Repaired);
    assert_eq!(report.resources["B"], Drift::Unchanged);
    assert_eq!(world.cloud.log(), ["update A"]);
    assert_eq!(world.cloud.get(a).unwrap().size, 1);
    assert_eq!(world.rows("unit"), rows);
    assert!(world.plan(&pair("eu")).unwrap().is_noop());
}

#[test]
fn replacing_both_peers_holds_back_consumers_until_the_cycle_recovers() {
    let mut world = nodes();
    world.options.concurrency = 1;
    let app = |region: &str| {
        let mut doc = pair(region);
        let resources = doc["resources"].as_array_mut().unwrap();
        resources[0]["props"]["region"] = json!(region);
        resources.insert(0, widget("Client", json!({"label":reference("B","name")})));
        doc
    };
    let original = world.deploy(&app("eu")).unwrap();
    let client = original.resources["Client"]["name"].as_str().unwrap();
    let desired = app("west");
    world.cloud.fail(&["A"]);
    assert!(world.deploy(&desired).is_err());
    assert_eq!(
        world.cloud.get(client).unwrap().label,
        original.resources["B"]["name"]
    );
    world.cloud.fail(&[]);
    let final_state = world.deploy(&desired).unwrap();
    for (id, other) in [("A", "B"), ("B", "A")] {
        assert_ne!(
            original.resources[id]["name"],
            final_state.resources[id]["name"]
        );
        assert_eq!(
            world.row(id).unwrap().current().inputs().given["peer"]
                .wiring
                .as_str(),
            final_state.resources[other]["name"].as_str()
        );
    }
    assert_eq!(
        world.cloud.get(client).unwrap().label,
        final_state.resources["B"]["name"]
    );
    assert_eq!(world.cloud.names().len(), 3);
    assert!(world.plan(&desired).unwrap().is_noop());
}

#[test]
fn protection_on_one_peer_blocks_all_changes_to_the_cycle() {
    let world = nodes();
    let mut protected = pair("eu");
    protected["resources"][1]["protect"] = json!(true);
    world.deploy(&protected).unwrap();
    let before = world.rows("unit");
    world.cloud.clear_log();
    let mut next = pair("west");
    next["resources"][0]["props"]["region"] = json!("north");
    let error = world.deploy(&next).unwrap_err();
    assert!(error.to_string().contains("protect"), "{error}");
    assert!(world.cloud.log().is_empty());
    assert_eq!(world.rows("unit"), before);
}

#[test]
fn an_adoption_in_a_cycle_survives_the_reservation_before_its_write() {
    let mut world = nodes();
    world.deploy(&pair("eu")).unwrap();
    let a = world.row("A").unwrap();
    let name = a.current().attrs().unwrap()["name"]
        .as_str()
        .unwrap()
        .to_owned();
    world.cloud.replace_by_hand(&name);
    let uid = {
        let mut cloud = world.cloud.state();
        let copy = cloud.widgets.get_mut(&name).unwrap();
        copy.owner = Some("test".into());
        copy.writer = Some(a.current().instance().into());
        copy.uid
    };
    world.options.force = true;
    let error = world.plan(&pair("eu")).unwrap_err().to_string();
    assert!(error.contains("its recorded object is gone"), "{error}");
    world.options.adopt = true;
    let plan = world.plan(&pair("eu")).unwrap();
    assert!(plan.change("A").unwrap().adopting, "{plan}");
    world.deploy(&pair("eu")).unwrap();
    let taken = world.cloud.get(&name).unwrap();
    assert_eq!(taken.uid, uid);
    assert_eq!(world.row("A").unwrap().status(), Status::Live);
    world.options.adopt = false;
    assert!(world.plan(&pair("eu")).unwrap().is_noop());
}

fn copied_after_approval(world: &World, id: &str) -> (String, common::Stored) {
    let row = world.row(id).unwrap();
    let name = row.current().attrs().unwrap()["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut cloud = world.cloud.state();
    let mut copy = cloud.widgets.remove(&name).unwrap();
    cloud.uids += 1;
    copy.uid = cloud.uids;
    copy.owner = Some("test".into());
    copy.writer = Some(row.current().instance().into());
    (name, copy)
}

#[test]
fn a_copy_that_appears_before_a_missing_object_is_made_again_stops_for_adoption() {
    for (cycle, accept) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut world = nodes();
        let app = if cycle {
            pair("eu")
        } else {
            document(json!([widget("A", json!({"region": "eu"}))]))
        };
        world.deploy(&app).unwrap();
        let (name, copy) = copied_after_approval(&world, "A");
        world.options.force = true;
        world.options.adopt = true;
        let plan = world.plan(&app).unwrap();
        let change = plan.change("A").unwrap();
        assert_eq!(
            (change.action, change.adopting),
            (Action::Create, false),
            "{plan}"
        );
        let rows = world.rows("unit");
        let appears = Meanwhile(
            |_: &Plan| {
                world
                    .cloud
                    .state()
                    .widgets
                    .insert(name.clone(), copy.clone());
            },
            accept,
        );
        let deployed = world.deploy_with(&app, &appears);
        let refused = deployed.err().map(|error| error.to_string());
        if accept {
            assert_eq!(refused, None, "cycle {cycle}");
            assert_eq!(world.cloud.get(&name).unwrap().uid, copy.uid);
            assert_eq!(world.row("A").unwrap().status(), Status::Live);
            world.options.adopt = false;
            assert!(world.plan(&app).unwrap().is_noop(), "cycle {cycle}");
            continue;
        }
        assert_eq!(
            refused.as_deref(),
            Some(
                "A: stopped before taking ownership of an existing target. Deploy again to review the adoption"
            ),
            "cycle {cycle}"
        );
        assert_eq!(world.rows("unit"), rows, "cycle {cycle}");
        assert_eq!(world.cloud.get(&name).unwrap(), copy, "cycle {cycle}");
    }
}

#[test]
fn an_explicit_adoption_can_take_over_a_newly_occupied_peer() {
    let mut world = nodes();
    world.options.adopt = true;
    world.deploy(&pair("eu")).unwrap();
    let mut next = pair("west");
    next["resources"][1]["adopt"] = json!(false);
    let taken = Mutex::new(String::new());
    assert!(world.deploy_with(&next, &occupy(&world, &taken)).is_err());
    let target = taken.lock().unwrap().clone();
    assert_eq!(world.cloud.get(&target).unwrap().owner, None);
    next["resources"][1]["adopt"] = json!(true);
    world.options.adopt = false;
    world.deploy_with(&next, &occupy(&world, &taken)).unwrap();
    let target = taken.lock().unwrap().clone();
    assert_eq!(
        world.cloud.get(&target).unwrap().owner.as_deref(),
        Some("test")
    );
    assert!(world.plan(&next).unwrap().is_noop());
}

#[test]
fn a_stable_peer_attribute_can_be_used_in_props_as_well_as_grants() {
    let world = World::new();
    let mut a = peer("A", "B", "name", false);
    a["props"]["target"] = reference("B", "name");
    a["given"] = json!({});
    let app = document(json!([a, peer("B", "A", "name", false)]));
    let deployed = world.deploy(&app).unwrap();
    assert_eq!(
        serde_json::to_value(&world.row("A").unwrap().current().inputs().props).unwrap()["target"],
        deployed.resources["B"]["name"]
    );
    assert!(world.plan(&app).unwrap().is_noop());
    world.destroy("unit").unwrap();
}

#[test]
fn a_cycle_waits_for_an_unpredictable_external_output_and_resumes_both_peers() {
    for concurrency in [1, 8] {
        let mut world = World::new();
        world.options.concurrency = concurrency;
        world.cloud.state().foresees_nothing = true;
        let app = |fail, size| {
            let mut a = peer("A", "B", "name", fail);
            a["props"]["size"] = reference("Source", "size");
            document(json!([
                a,
                peer("B", "A", "name", false),
                widget("Source", json!({"size":size})),
                widget("Unrelated", json!({})),
                widget("Client", json!({"label":reference("B","name")}))
            ]))
        };
        world.plan(&app(true, 3)).unwrap();
        assert!(world.rows("unit").is_empty());
        let err = world.deploy(&app(true, 3)).unwrap_err().to_string();
        assert!(err.contains("interrupted function"), "{err}");
        let a = world.row("A").unwrap();
        let b = world.row("B").unwrap();
        assert_eq!(
            serde_json::to_value(&a.current().inputs().props).unwrap()["size"],
            3
        );
        assert!(world.row("Unrelated").is_some());
        assert!(world.row("Client").is_none());
        world.deploy(&app(false, 3)).unwrap();
        world.deploy(&app(false, 8)).unwrap();
        let updated = world.row("A").unwrap();
        assert_eq!(updated.current().instance(), a.current().instance());
        assert_eq!(
            serde_json::to_value(&updated.current().inputs().props).unwrap()["size"],
            8
        );
        assert_eq!(
            world.row("B").unwrap().current().instance(),
            b.current().instance()
        );
        assert!(world.plan(&app(false, 8)).unwrap().is_noop());
        world.destroy("unit").unwrap();
    }
}

#[test]
fn a_failed_external_dependency_cannot_leave_half_a_cycle_reserved() {
    let world = World::new();
    let mut a = peer("A", "B", "name", false);
    a["props"]["input"] = reference("Source", "given");
    let app = document(json!([a, peer("B","A","name",false),
        {"id":"Source","type":"Test.Func","props":{"fail":true}}]));
    let err = world.deploy(&app).unwrap_err().to_string();
    assert!(err.contains("interrupted function"), "{err}");
    assert!(world.row("A").is_none());
    assert!(world.row("B").is_none());
}

#[test]
fn a_late_replacement_requires_a_new_plan_before_either_peer_changes() {
    let world = nodes();
    world.cloud.state().foresees_nothing = true;
    let app = |name| {
        let mut app = pair("eu");
        app["resources"][1]["props"]["region"] = reference("Source", "name");
        app["resources"]
            .as_array_mut()
            .unwrap()
            .push(widget("Source", json!({"name": name})));
        app
    };
    world.deploy(&app("eu")).unwrap();
    let before = [world.row("A"), world.row("B")];
    let err = world.deploy(&app("west")).unwrap_err().to_string();
    assert!(err.contains("Plan again"), "{err}");
    assert_eq!(before, [world.row("A"), world.row("B")]);
    world.deploy(&app("west")).unwrap();
    assert!(world.plan(&app("west")).unwrap().is_noop());
}

#[test]
fn saved_cycles_keep_the_reviewed_generation_through_an_interrupted_replacement() {
    for delete_first in [false, true] {
        let world = nodes();
        world.cloud.state().delete_first = delete_first;
        let engine = world.engine();
        let approve = |region| {
            let input = spelter_core::Document::read(&pair(region)).unwrap();
            let (_, saved) = block_on(engine.save(&input)).unwrap();
            spelter_engine::SavedPlan::read(serde_json::to_value(saved).unwrap()).unwrap()
        };
        let create = approve("eu");
        let (old, created) = block_on(engine.apply_saved(&create, create.digest(), false)).unwrap();
        assert_eq!(created.effects.len(), 2);
        let next = approve("west");
        let apply = || block_on(engine.apply_saved(&next, next.digest(), false));
        world.cloud.fail(&["A"]);
        assert!(apply().is_err());
        let pending = world.row("A").unwrap().current().instance().to_owned();
        world.cloud.fail(&[]);
        let (new, receipt) = apply().unwrap();
        next.verify_receipt(&receipt).unwrap();
        assert_eq!(world.row("A").unwrap().current().instance(), pending);
        assert_ne!(new.resources["A"]["name"], old.resources["A"]["name"]);
        assert_eq!(
            world.row("B").unwrap().current().inputs().given["peer"]
                .wiring
                .as_str(),
            new.resources["A"]["name"].as_str()
        );
        assert_eq!(world.cloud.names().len(), 2);
        assert!(apply().unwrap().1.effects.is_empty());
    }
}

#[test]
fn partial_cycle_reserves_both_peers_and_preserves_every_unselected_row() {
    let mut world = World::new();
    world
        .deploy(&document(json!([widget("Keep", json!({}))])))
        .unwrap();
    let before = world.row("Keep");
    let full = document(json!([
        peer("A", "B", "name", false),
        peer("B", "A", "name", false),
        widget("New", json!({}))
    ]));
    let mut doc = spelter_core::Document::read(&full).unwrap();
    let root = ["A".to_owned()];
    let err = spelter_engine::Selection::project(&mut doc, &root, &["B".into()]).unwrap_err();
    assert!(err.to_string().contains("A -> B"));
    world.options.selection = spelter_engine::Selection::project(&mut doc, &root, &[]).unwrap();
    let deployed = world.deploy(&doc.write()).unwrap();
    assert_eq!(deployed.resources.len(), 2);
    assert_eq!(
        deployed.resources["A"]["given"]["peer"]["wiring"],
        deployed.resources["B"]["name"]
    );
    assert_eq!(world.row("Keep"), before);
    assert!(world.row("New").is_none());
    assert!(world.plan(&doc.write()).unwrap().is_noop());
    assert!(world.plan(&full).is_err());
}

fn unforeseen() -> World {
    let world = nodes();
    world.cloud.state().foresees_nothing = true;
    world
}

/// `Id` knows the name of `Front` beforehand, `Role` needs what the cloud gave
/// `Id`, and `Front` what it gave `Role`.
fn ordered(region: &str, size: u32) -> Value {
    let front = json!({"id": "Front", "type": "Test.Node", "props": {"region": region, "size": size},
        "given": {"role": {"capability": "Test.Assume", "on": ["Role"], "wiring": reference("Role", "arn"), "allow": []}}});
    document(json!([
        front,
        widget(
            "Role",
            json!({"region": reference("Id", "arn"), "size": size})
        ),
        widget(
            "Id",
            json!({"region": reference("Front", "name"), "size": size})
        ),
    ]))
}

#[test]
fn a_circle_is_written_in_the_order_of_what_is_not_known_beforehand() {
    for concurrency in [1, 8] {
        let mut world = unforeseen();
        world.options.concurrency = concurrency;
        let plan = world.plan(&ordered("eu", 1)).unwrap();
        assert!(plan.changes.iter().all(|c| c.action == Action::Create));
        let deployed = world.deploy(&ordered("eu", 1)).unwrap();
        assert_eq!(
            world.cloud.log(),
            ["create Id", "create Role", "create Front"]
        );
        assert_eq!(
            world.row("Front").unwrap().current().inputs().given["role"].wiring,
            deployed.resources["Role"]["arn"].as_str().unwrap().into()
        );
        assert!(world.plan(&ordered("eu", 1)).unwrap().is_noop());

        world.cloud.clear_log();
        world.deploy(&ordered("eu", 2)).unwrap();
        assert_eq!(
            world.cloud.log(),
            ["update Id", "update Role", "update Front"]
        );

        world.cloud.clear_log();
        world.destroy("unit").unwrap();
        assert_eq!(
            world.cloud.log(),
            ["delete Front", "delete Role", "delete Id"]
        );
        assert!(world.rows("unit").is_empty());
    }
}

#[test]
fn a_member_whose_name_is_used_keeps_it_when_a_deploy_stops_halfway() {
    for (failing, written) in [
        ("Id", vec![]),
        ("Role", vec!["create Id"]),
        ("Front", vec!["create Id", "create Role"]),
    ] {
        let world = unforeseen();
        world.cloud.fail(&[failing]);
        world.deploy(&ordered("eu", 1)).unwrap_err();
        assert_eq!(world.cloud.log(), written);
        let front = world.row("Front").unwrap();
        assert_eq!(front.status(), Status::Pending(Step::Create), "{failing}");
        assert_eq!(
            front.current().inputs().given.is_empty(),
            failing != "Front"
        );
        assert_eq!(world.row("Role").is_some(), failing != "Id");

        world.cloud.fail(&[]);
        let deployed = world.deploy(&ordered("eu", 1)).unwrap();
        assert_eq!(
            world.cloud.log(),
            ["create Id", "create Role", "create Front"]
        );
        assert_eq!(
            world.row("Front").unwrap().current().instance(),
            front.current().instance()
        );
        assert_eq!(
            world
                .row("Id")
                .unwrap()
                .current()
                .inputs()
                .props
                .get("region")
                .unwrap()
                .as_str(),
            deployed.resources["Front"]["name"].as_str()
        );
        assert_eq!(world.cloud.names().len(), 3);
        assert!(world.plan(&ordered("eu", 1)).unwrap().is_noop());

        let world = unforeseen();
        world.cloud.fail(&[failing]);
        world.deploy(&ordered("eu", 1)).unwrap_err();
        world.destroy("unit").unwrap();
        assert!(
            world.rows("unit").is_empty() && world.cloud.names().is_empty(),
            "{failing}"
        );
    }
}

#[test]
fn replacing_the_member_others_know_by_name_replaces_the_circle_in_order() {
    let world = unforeseen();
    let old = world.deploy(&ordered("eu", 1)).unwrap();
    world.cloud.clear_log();
    let new = world.deploy(&ordered("west", 1)).unwrap();
    assert_eq!(
        world.cloud.log(),
        [
            "create Id",
            "create Role",
            "create Front",
            "delete Front",
            "delete Role",
            "delete Id"
        ]
    );
    for id in ["Front", "Role", "Id"] {
        assert_ne!(old.resources[id]["name"], new.resources[id]["name"], "{id}");
        assert!(world.row(id).unwrap().retired().is_empty());
    }
    assert_eq!(world.cloud.names().len(), 3);
    assert!(world.plan(&ordered("west", 1)).unwrap().is_noop());
}

#[test]
fn a_replaced_circle_is_deleted_in_the_order_it_was_built_for() {
    let circle = |region: &str, of_b: &str, of_a: &str| {
        let mut nodes = [peer("A", "B", of_b, false), peer("B", "A", of_a, false)];
        for node in &mut nodes {
            node["type"] = json!("Test.Node");
            node["props"] = json!({"region": region});
        }
        document(json!(nodes))
    };
    let world = unforeseen();
    world.deploy(&circle("eu", "arn", "name")).unwrap();
    world.cloud.clear_log();
    world.deploy(&circle("west", "name", "arn")).unwrap();
    assert_eq!(
        world.cloud.log(),
        ["create A", "create B", "delete A", "delete B"]
    );
}

#[test]
fn what_needs_one_of_a_circle_goes_before_all_of_it() {
    let mut world = nodes();
    world.options.concurrency = 1;
    let mut deployed = pair("eu");
    let mut user = peer("C", "B", "name", false);
    user["type"] = json!("Test.Node");
    user["props"] = json!({"region": "eu"});
    deployed["resources"].as_array_mut().unwrap().push(user);
    world.deploy(&deployed).unwrap();
    world.recorder.0.lock().unwrap().clear();
    world.deploy(&document(json!([]))).unwrap();
    let mut heard = world.recorder.0.lock().unwrap().clone();
    heard.retain(|line| line.starts_with("finished "));
    assert_eq!(
        heard,
        [
            "finished C Delete",
            "finished A Delete",
            "finished B Delete"
        ]
    );
}

#[test]
fn a_saved_plan_writes_a_circle_in_the_same_order() {
    let mut world = nodes();
    world.options.concurrency = 8;
    world.deploy(&ordered("eu", 1)).unwrap();
    world.cloud.clear_log();
    let engine = world.engine();
    let input = spelter_core::Document::read(&ordered("eu", 2)).unwrap();
    let (_, saved) = block_on(engine.save(&input)).unwrap();
    let saved = spelter_engine::SavedPlan::read(serde_json::to_value(saved).unwrap()).unwrap();
    world.cloud.fail(&["Role"]);
    let apply = || block_on(engine.apply_saved(&saved, saved.digest(), false));
    assert!(apply().is_err());
    assert_eq!(world.cloud.log(), ["update Id"]);
    world.cloud.fail(&[]);
    apply().unwrap();
    assert_eq!(
        world.cloud.log(),
        ["update Id", "update Role", "update Front"]
    );
}

#[test]
fn a_plan_that_waits_for_a_value_is_not_saved_and_says_which() {
    let world = unforeseen();
    let doc = spelter_core::Document::read(&ordered("eu", 1)).unwrap();
    let error = block_on(world.engine().save(&doc)).map(drop).unwrap_err();
    assert_eq!(
        error.to_string(),
        "a saved plan holds every value, and Front needs Role.arn, which is known only after a deploy. Deploy once without saving the plan, or save it without what needs that value"
    );
}

#[test]
fn the_props_of_a_member_known_by_name_cannot_wait_for_the_circle() {
    let world = nodes();
    let mut doc = ordered("eu", 1);
    doc["resources"][0]["props"]["label"] = reference("Role", "arn");
    assert_eq!(
        world.deploy(&doc).unwrap_err().to_string(),
        "Id uses the name of Front before Front is written, so state records Front first, and its props cannot wait for Role.arn. Give it to Front through a binding, or take it out of the circle"
    );
    assert!(world.rows("unit").is_empty() && world.cloud.log().is_empty());
}

#[test]
fn an_existing_member_joins_a_circle_and_leaves_it_without_a_new_name() {
    let world = unforeseen();
    let alone = document(json!([{"id": "Front", "type": "Test.Node", "props": {"region": "eu"}}]));
    let name =
        |world: &World| world.row("Front").unwrap().current().attrs().unwrap()["name"].clone();
    world.deploy(&alone).unwrap();
    let before = name(&world);
    world.cloud.clear_log();
    world.deploy(&ordered("eu", 1)).unwrap();
    assert_eq!(
        world.cloud.log(),
        ["create Id", "create Role", "observe Front"]
    );
    assert_eq!(name(&world), before);
    world.cloud.clear_log();
    world.deploy(&alone).unwrap();
    assert_eq!(
        world.cloud.log(),
        ["observe Front", "delete Role", "delete Id"]
    );
    assert_eq!(name(&world), before);
    assert_eq!(world.cloud.names().len(), 1);
}

#[test]
fn a_member_known_by_name_may_have_the_name_of_one_it_waits_for_in_its_props() {
    let world = unforeseen();
    let mut doc = ordered("eu", 1);
    doc["resources"][1]["type"] = json!("Test.Node");
    doc["resources"][0]["props"]["label"] = reference("Role", "name");
    world.cloud.fail(&["Role"]);
    world.deploy(&doc).unwrap_err();
    let role = world.row("Role").unwrap();
    let front = world.row("Front").unwrap();
    assert!(
        front
            .current()
            .inputs()
            .props
            .get("label")
            .unwrap()
            .as_str()
            .is_some()
    );
    world.cloud.fail(&[]);
    let deployed = world.deploy(&doc).unwrap();
    assert_eq!(
        world.cloud.log(),
        ["create Id", "create Role", "create Front"]
    );
    assert_eq!(
        world.row("Role").unwrap().current().instance(),
        role.current().instance()
    );
    let name = deployed.resources["Front"]["name"].as_str().unwrap();
    assert_eq!(
        world.cloud.get(name).unwrap().label,
        deployed.resources["Role"]["name"]
    );
    assert!(world.plan(&doc).unwrap().is_noop());
}

#[test]
fn a_member_that_turns_out_to_need_a_new_name_stops_the_deploy_before_its_write() {
    let mut world = unforeseen();
    let node = Node {
        cloud: world.cloud.clone(),
        replaced_by_a_grant: true,
        ties: false,
    };
    world.providers.insert("Test.Node", None, Arc::new(node));
    world.deploy(&ordered("eu", 1)).unwrap();
    let before = world.row("Front");
    let mut next = ordered("eu", 1);
    next["resources"][1]["props"]["name"] = json!("another-role");
    let error = world.deploy(&next).unwrap_err().to_string();
    assert!(
        error.contains("others already use the name it had when planned. Plan again"),
        "{error}"
    );
    assert_eq!(world.row("Front"), before);
    let error = world.plan(&next).unwrap_err().to_string();
    assert!(
        error.contains("a new name for one of Id, Role, Front leads back to a new name for itself"),
        "{error}"
    );
}

fn tied() -> World {
    let mut world = nodes();
    let node = Node {
        cloud: world.cloud.clone(),
        replaced_by_a_grant: false,
        ties: true,
    };
    world.providers.insert("Test.Node", None, Arc::new(node));
    world
}

/// Each uses the name of the next, and the last that of the first.
fn ring(ids: &[&str], size: u64) -> Vec<Value> {
    let next = ids.iter().cycle().skip(1);
    let nodes = ids.iter().zip(next).map(|(id, next)| {
        let mut node = peer(id, next, "name", false);
        node["type"] = json!("Test.Node");
        node["props"] = json!({"size": if *id == "B" { size } else { 1 }});
        node
    });
    nodes.collect()
}

#[test]
fn one_of_a_ring_goes_up_empty_and_the_others_follow_from_its_user_on() {
    let world = tied();
    let doc = document(json!(ring(&["A", "B", "C"], 1)));
    let plan = world.plan(&doc).unwrap().to_string();
    assert!(
        plan.contains("goes up empty first, since C uses its name before it is there"),
        "{plan}"
    );
    world.deploy(&doc).unwrap();
    let log = ["empty A", "create C", "create B", "create A"];
    assert_eq!(world.cloud.log(), log);
    assert!(world.plan(&doc).unwrap().is_noop());
}

#[test]
fn a_ring_beside_something_that_cannot_be_planned_says_only_that() {
    let world = tied();
    let doc = |region: &str, ring: Vec<Value>| {
        let mut all = vec![widget("Kept", json!({"region": region}))];
        all[0]["protect"] = json!(true);
        all.extend(ring);
        document(json!(all))
    };
    world.deploy(&doc("eu", Vec::new())).unwrap();
    let refused = world.plan(&doc("west", ring(&["A", "B"], 1))).unwrap_err();
    assert!(refused.to_string().contains("Kept"), "{refused}");
}

#[test]
fn what_is_tied_to_one_that_somebody_deleted_is_written_again_after_it() {
    let world = tied();
    let doc = |size| document(json!(ring(&["A", "B", "C"], size)));
    let first = world.deploy(&doc(1)).unwrap();
    let b = first.resources["B"]["name"].as_str().unwrap().to_owned();
    let gone = || drop(world.cloud.state().widgets.remove(&b));

    gone();
    world.cloud.clear_log();
    let approve = &spelter_engine::ApprovePlanned;
    let report = block_on(world.engine().repair("test", "unit", approve)).unwrap();
    assert_eq!(world.cloud.log(), ["create B", "observe A"]);
    assert_eq!(report.resources["B"], Drift::Repaired);
    assert_eq!(report.resources["A"], Drift::Rewritten);
    assert_eq!(report.resources["C"], Drift::Unchanged);

    gone();
    world.cloud.clear_log();
    world.deploy(&doc(2)).unwrap();
    assert_eq!(world.cloud.log(), ["create B", "observe A"]);
    assert!(world.plan(&doc(2)).unwrap().is_noop());

    let a = first.resources["A"]["name"].as_str().unwrap().to_owned();
    gone();
    world.cloud.state().widgets.remove(&a);
    world.cloud.clear_log();
    let plan = world.plan(&doc(3)).unwrap().to_string();
    let says = "is written again, since A is made again and it is still tied to the one before";
    assert!(plan.contains(says), "{plan}");
    world.deploy(&doc(3)).unwrap();
    assert_eq!(world.cloud.log(), ["create B", "create A", "observe C"]);
}

#[test]
fn a_plan_shows_who_reads_what_is_written_again() {
    let world = tied();
    let doc = |size: u64| {
        let mut all = ring(&["A", "B"], size);
        all[0]["props"] = json!({"unknown": true});
        all.push(widget("Reader", json!({"label": reference("A", "arn")})));
        all.push(widget("Next", json!({"label": reference("Reader", "arn")})));
        document(json!(all))
    };
    let first = world.deploy(&doc(1)).unwrap();
    let b = first.resources["B"]["name"].as_str().unwrap().to_owned();
    world.cloud.state().widgets.remove(&b);
    let plan = world.plan(&doc(2)).unwrap();
    let change = |id: &str| plan.change(id).unwrap();
    assert_eq!(change("A").action, Action::Update, "{plan}");
    assert!(change("Reader").conditional, "{plan}");
    assert_eq!(change("Next").action, Action::Noop, "{plan}");
    world.deploy(&doc(2)).unwrap();
    assert!(world.plan(&doc(2)).unwrap().is_noop());
}

#[test]
fn what_others_are_tied_to_is_not_made_again_by_a_plan_that_did_not_know() {
    let world = tied();
    let doc = |name: &str| {
        let mut all = ring(&["A", "B"], 1);
        all[1] =
            json!({"id": "B", "type": "Test.Node", "props": {"label": reference("P", "name")}});
        all.push(widget("P", json!({"name": name, "unknown": true})));
        document(json!(all))
    };
    let first = world.deploy(&doc("one")).unwrap();
    let b = first.resources["B"]["name"].as_str().unwrap().to_owned();
    let gone = Meanwhile(
        |_: &Plan| drop(world.cloud.state().widgets.remove(&b)),
        true,
    );
    let late = world
        .deploy_with(&doc("two"), &gone)
        .unwrap_err()
        .to_string();
    assert!(
        late.contains("it was deleted after planning, and what uses it has to be written again as well. Plan again"),
        "{late}"
    );
    world.cloud.clear_log();
    world.deploy(&doc("two")).unwrap();
    assert_eq!(world.cloud.log()[..2], ["create B", "observe A"]);
}
