mod common;
use common::{World, document, reference, widget};
use serde_json::{Value, json};
use spelter_core::{Status, Step};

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
    assert_eq!(a.status, Status::Pending(Step::Create));
    let deployment = world.deploy(&app(false)).unwrap();
    assert_eq!(world.row("A").unwrap().current.instance, a.current.instance);
    assert_eq!(world.row("B").unwrap().current.instance, b.current.instance);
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
fn circular_use_of_a_late_attribute_fails_before_writes() {
    let world = World::new();
    let doc = document(json!([
        peer("A", "B", "given", false),
        peer("B", "A", "name", false)
    ]));
    let err = world.deploy(&doc).unwrap_err().to_string();
    assert!(err.contains("stable attribute"), "{err}");
    assert!(world.rows("unit").is_empty());
}

use futures::executor::block_on;
use spelter_core::{BoxFuture, Data, Result};
use spelter_engine::{
    Action, Apply, ApproveAll, Delete, Drift, Identity, Observe, Observed, PlanRequest, Planned,
    Provider,
};
use std::sync::{Arc, Mutex};

/// This provider's address is always generated from its instance. Capture
/// its ownership probe so a test can simulate a race with another owner.
struct Node {
    cloud: common::Cloud,
    probe: Arc<Mutex<String>>,
}

impl Provider for Node {
    fn stable_identity(&self, id: Identity<'_>) -> Option<Value> {
        Some(json!({"name": id.physical_name()}))
    }
    fn observe<'a>(&'a self, req: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        if req.identity.id == "A" {
            *self.probe.lock().unwrap() = req.identity.physical_name();
        }
        self.cloud.observe(req)
    }
    fn plan<'a>(&'a self, req: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        self.cloud.plan(req)
    }
    fn apply<'a>(&'a self, req: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        self.cloud.apply(req)
    }
    fn delete<'a>(&'a self, req: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        self.cloud.delete(req)
    }
}

fn nodes() -> (World, Arc<Mutex<String>>) {
    let mut world = World::new();
    let probe = Arc::new(Mutex::new(String::new()));
    world.providers.insert(
        "Test.Node",
        None,
        Arc::new(Node {
            cloud: world.cloud.clone(),
            probe: probe.clone(),
        }),
    );
    (world, probe)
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
        let (world, _) = nodes();
        world.cloud.state().delete_first = delete_first;
        let old = world.deploy(&pair("eu")).unwrap();
        let old_name = old.resources["A"]["name"].as_str().unwrap();
        let next = pair("west");
        let plan = world.plan(&next).unwrap();
        assert_eq!(plan.changes[0].action, Action::Update);
        assert_eq!(plan.changes[1].action, Action::Replace);
        world.cloud.fail(&["A"]);
        assert!(block_on(world.engine().apply(plan, &ApproveAll)).is_err());
        let pending = world.row("A").unwrap();
        assert_eq!(pending.status, Status::Pending(Step::Replace));
        assert_eq!(world.cloud.get(old_name).is_none(), delete_first);
        world.cloud.fail(&[]);
        let deployed = world.deploy(&next).unwrap();
        assert_ne!(deployed.resources["A"]["name"], old_name);
        assert_eq!(deployed.resources["B"], old.resources["B"]);
        assert_eq!(
            world.row("A").unwrap().current.instance,
            pending.current.instance
        );
        assert_eq!(
            world.row("B").unwrap().current.inputs.given["peer"]
                .wiring
                .as_str(),
            deployed.resources["A"]["name"].as_str()
        );
        assert_eq!(world.cloud.names().len(), 2);
        assert!(world.cloud.get(old_name).is_none());
        assert!(world.plan(&next).unwrap().is_noop());
    }
}

#[test]
fn a_foreign_target_blocks_the_entire_cycle_before_writes() {
    for delete_first in [false, true] {
        let (world, probe) = nodes();
        world.cloud.state().delete_first = delete_first;
        world.deploy(&pair("eu")).unwrap();
        let before = world.rows("unit");
        let plan = world.plan(&pair("west")).unwrap();
        let target = probe.lock().unwrap().clone();
        world.cloud.insert_foreign(&target);
        world.cloud.clear_log();
        assert!(block_on(world.engine().apply(plan, &ApproveAll)).is_err());
        assert!(world.cloud.log().is_empty());
        assert_eq!(world.rows("unit"), before);
        world.destroy("unit").unwrap();
        assert_eq!(world.cloud.names(), [target]);
    }
}

#[test]
fn a_missing_member_of_a_deployed_cycle_can_be_repaired_without_the_program() {
    let (world, _) = nodes();
    let original = world.deploy(&pair("eu")).unwrap();
    let a = original.resources["A"]["name"].as_str().unwrap();
    let b = original.resources["B"]["name"].as_str().unwrap();
    world.cloud.state().widgets.remove(a);
    world.cloud.clear_log();
    let report = block_on(world.engine().repair("test", "unit")).unwrap();
    assert_eq!(report.resources["A"], Drift::Repaired);
    assert_eq!(report.resources["B"], Drift::Unchanged);
    assert_eq!(world.cloud.log(), ["create A"]);
    assert!(world.cloud.get(a).is_some());
    world.cloud.state().widgets.remove(a);
    world.cloud.state().widgets.remove(b);
    let repaired = block_on(world.engine().repair("test", "unit")).unwrap();
    assert!(repaired.resources.values().all(|d| *d == Drift::Repaired));
    assert!(world.plan(&pair("eu")).unwrap().is_noop());
}

#[test]
fn replacing_both_peers_holds_back_consumers_until_the_cycle_recovers() {
    let (mut world, _) = nodes();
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
            world.row(id).unwrap().current.inputs.given["peer"]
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
    let (world, _) = nodes();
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
fn an_explicit_adoption_can_take_over_a_newly_occupied_peer() {
    let (mut world, probe) = nodes();
    world.options.adopt = true;
    world.deploy(&pair("eu")).unwrap();
    let mut next = pair("west");
    next["resources"][1]["adopt"] = json!(false);
    let plan = world.plan(&next).unwrap();
    let target = probe.lock().unwrap().clone();
    world.cloud.insert_foreign(&target);
    assert!(block_on(world.engine().apply(plan, &ApproveAll)).is_err());
    assert_eq!(world.cloud.get(&target).unwrap().owner, None);
    next["resources"][1]["adopt"] = json!(true);
    world.options.adopt = false;
    let plan = world.plan(&next).unwrap();
    let target = probe.lock().unwrap().clone();
    world.cloud.insert_foreign(&target);
    block_on(world.engine().apply(plan, &ApproveAll)).unwrap();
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
        serde_json::to_value(&world.row("A").unwrap().current.inputs.props).unwrap()["target"],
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
            serde_json::to_value(&a.current.inputs.props).unwrap()["size"],
            3
        );
        assert!(world.row("Unrelated").is_some());
        assert!(world.row("Client").is_none());
        world.deploy(&app(false, 3)).unwrap();
        world.deploy(&app(false, 8)).unwrap();
        let updated = world.row("A").unwrap();
        assert_eq!(updated.current.instance, a.current.instance);
        assert_eq!(
            serde_json::to_value(&updated.current.inputs.props).unwrap()["size"],
            8
        );
        assert_eq!(world.row("B").unwrap().current.instance, b.current.instance);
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
    let (world, _) = nodes();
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
