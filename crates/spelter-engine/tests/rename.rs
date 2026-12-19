mod common;

use common::{World, document, reference, widget};
use futures::executor::block_on;
use serde_json::{Value, json};
use spelter_core::{Document, LocalState, StateStore, Status, Step};
use spelter_engine::{Action, ApproveAll};

fn moved(id: &str, former: &[&str]) -> Value {
    let mut r = widget(id, json!({}));
    r["renamedFrom"] = json!(former);
    r
}

#[test]
fn a_protected_move_keeps_the_physical_name_and_rewrites_dependencies() {
    let world = World::new();
    let app = |id: &str, old: &[&str]| {
        let mut r = moved(id, old);
        r["protect"] = json!(true);
        document(json!([
            r,
            widget("Client", json!({"label":reference(id,"name")}))
        ]))
    };
    world.deploy(&app("Old", &[])).unwrap();
    let was = world.row("Old").unwrap();
    let names = world.cloud.names();
    world.cloud.clear_log();
    let next = app("Assets", &["Old"]);
    let plan = world.plan(&next).unwrap();
    assert!(plan.to_string().contains("renamed from Old"));
    assert_eq!(plan.change("Assets").unwrap().action, Action::Update);
    assert_eq!(world.row("Old").unwrap(), was);
    block_on(world.engine().apply(plan, &ApproveAll)).unwrap();
    assert_eq!(world.cloud.log(), ["observe Assets"]);
    assert_eq!(world.cloud.names(), names);
    assert_eq!(
        world.row("Assets").unwrap().current().instance(),
        was.current().instance()
    );
    assert_eq!(
        world.row("Client").unwrap().current().upstream(),
        ["Assets"]
    );
    assert!(world.plan(&next).unwrap().is_noop());
    assert!(world.destroy("unit").is_err());
    let mut unprotect = next;
    unprotect["resources"][0]["protect"] = json!(false);
    world.deploy(&unprotect).unwrap();
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

#[test]
fn a_shift_and_reuse_of_the_old_id_survive_a_failed_reconcile() {
    let world = World::new();
    world
        .deploy(&document(json!([
            widget("A", json!({})),
            widget("B", json!({}))
        ])))
        .unwrap();
    let a = world.row("A").unwrap().current().clone();
    let b = world.row("B").unwrap().current().clone();
    let doc = document(json!([
        moved("B", &["A"]),
        widget("A", json!({})),
        moved("C", &["B"])
    ]));
    world.cloud.fail(&["B"]);
    assert!(world.deploy(&doc).is_err());
    assert_eq!(
        world.row("B").unwrap().status(),
        Status::Pending(Step::Update)
    );
    world.cloud.fail(&[]);
    world.deploy(&doc).unwrap();
    assert_eq!(world.row("B").unwrap().current().instance(), a.instance());
    assert_eq!(world.row("C").unwrap().current().instance(), b.instance());
    assert_ne!(world.row("A").unwrap().current().instance(), a.instance());
    assert_eq!(world.cloud.names().len(), 3);
    assert!(world.plan(&doc).unwrap().is_noop());
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

#[test]
fn histories_refuse_repeated_instances_before_a_move() {
    let world = World::new();
    world
        .deploy(&document(json!([widget("A", json!({}))])))
        .unwrap();
    let was = world.row("A").unwrap();
    world
        .deploy(&document(json!([moved("B", &["A"])])))
        .unwrap();
    block_on(
        block_on(world.state.lock("test", "unit"))
            .unwrap()
            .put(&was),
    )
    .unwrap();
    let last = document(json!([moved("C", &["B", "A"])]));
    world.cloud.clear_log();
    let error = world.deploy(&last).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("repeated generation instance in A and B")
            && message.contains("backup")
            && !message.contains("state delete"),
        "{message}"
    );
    assert!(world.cloud.log().is_empty());
}

#[test]
fn ambiguous_claims_and_swaps_fail_without_mutation() {
    let world = World::new();
    world
        .deploy(&document(json!([widget("A", json!({}))])))
        .unwrap();
    let original = world.rows("unit");
    for invalid in [
        json!([moved("B", &["A"]), moved("C", &["A"])]),
        json!([moved("B", &["A"]), moved("A", &["B"])]),
    ] {
        assert!(world.deploy(&document(invalid)).is_err());
        assert_eq!(world.rows("unit"), original);
    }
}

#[test]
fn a_crash_midway_through_installing_a_local_snapshot_is_replayed_under_lock() {
    let root = std::env::temp_dir().join(format!("spelter-move-{}", std::process::id()));
    let store = LocalState::new(&root);
    let world = World::new();
    let mut engine = world.engine();
    engine.state = &store;
    let deploy = |r| {
        block_on(engine.deploy(&Document::read(&document(json!([r]))).unwrap(), &ApproveAll))
            .unwrap()
    };
    deploy(widget("A", json!({})));
    let old = block_on(store.list("test", "unit")).unwrap().pop().unwrap();
    let new = moved("B", &["A"]);
    deploy(new.clone());
    let current = block_on(store.list("test", "unit")).unwrap().pop().unwrap();
    block_on(block_on(store.lock("test", "unit")).unwrap().put(&old)).unwrap();
    let journal = root.join("test/unit/migration.json");
    std::fs::write(&journal, serde_json::to_vec(&json!({"B":current})).unwrap()).unwrap();
    world.cloud.clear_log();
    deploy(new);
    assert!(world.cloud.log().is_empty());
    assert!(!journal.exists());
    assert_eq!(block_on(store.list("test", "unit")).unwrap(), [current]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn reusing_a_logical_id_cannot_steal_the_moved_physical_object() {
    let mut world = World::new();
    world.options.adopt = true;
    let original = widget("A", json!({"name":"fixed"}));
    world.deploy(&document(json!([original]))).unwrap();
    let before = world.rows("unit");
    let mut destination = widget("B", json!({"name":"fixed"}));
    destination["renamedFrom"] = json!(["A"]);
    for declarations in [
        json!([destination, original]),
        json!([original, destination]),
    ] {
        let error = world.deploy(&document(declarations)).unwrap_err();
        assert!(
            error.to_string().contains("same physical object"),
            "{error}"
        );
        assert_eq!(world.rows("unit"), before);
        assert_eq!(world.cloud.names(), ["fixed"]);
    }
}

#[test]
fn declared_ids_cannot_alias_saved_rows_even_when_a_rename_would_vacate_them() {
    let world = World::new();
    let original = document(json!([
        widget("Api", json!({})),
        widget("Other", json!({}))
    ]));
    world.deploy(&original).unwrap();
    let rows = world.rows("unit");
    let names = world.cloud.names();
    world.cloud.clear_log();
    for resources in [
        json!([widget("api", json!({}))]),
        json!([moved("api", &["Api"])]),
        json!([moved("api", &["Other"]), moved("Next", &["Api"])]),
        json!([widget("API", json!({})), moved("Next", &["Api"])]),
    ] {
        let doc = document(resources);
        let err = world.plan(&doc).unwrap_err().to_string();
        assert!(
            err.contains("Api") && err.contains("differ only in case"),
            "{err}"
        );
        assert!(world.deploy(&doc).is_err());
        assert_eq!(world.rows("unit"), rows);
        assert!(world.cloud.log().is_empty());
        assert_eq!(world.cloud.names(), names);
    }
    assert!(world.plan(&original).unwrap().is_noop());
}
