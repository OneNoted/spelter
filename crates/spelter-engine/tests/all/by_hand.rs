use crate::common;

use common::{World, document, widget};
use futures::executor::block_on;
use serde_json::{Value, json};
use spelter_core::{ByHand, Unseen};
use spelter_engine::{Drift, DriftReport, Engine, Options};

fn found(what: &str, blocks: bool) -> ByHand {
    ByHand::Found {
        what: format!("{what} is there."),
        undo: format!("remove {what}"),
        blocks,
    }
}

fn two() -> Value {
    document(json!([
        widget("Main", json!({ "name": "main", "size": 3 })),
        widget("Other", json!({ "name": "other", "size": 3 })),
    ]))
}

fn deployed(found: impl IntoIterator<Item = ByHand>) -> World {
    let world = World::new();
    world.deploy(&two()).unwrap();
    let found = found.into_iter().collect();
    world.cloud.state().by_hand.insert("main".into(), found);
    world.cloud.clear_log();
    world
}

fn drift(world: &World) -> DriftReport {
    block_on(world.engine().drift("test", "unit")).unwrap()
}

const SAID: &str =
    "Main: A policy is there. Spelter leaves it as it is. To undo it: `remove A policy`";

#[test]
fn what_somebody_added_is_named_and_left_alone() {
    let world = deployed([found("A policy", true)]);
    let plan = world.plan(&two()).unwrap();
    assert!(plan.is_noop());
    assert!(
        plan.render(false).ends_with(&format!("! {SAID}\n")),
        "{plan}"
    );
    let shown = serde_json::to_value(&plan).unwrap();
    assert_eq!(
        shown["by_hand"]["Main"][0]["found"]["undo"],
        "remove A policy"
    );
    let ours = world.cloud.state().ours.clone();
    assert_eq!(Vec::from_iter(ours), ["main", "other"]);

    let report = drift(&world);
    assert_eq!(report.resources["Main"], Drift::Unchanged);
    let said = report
        .sentences()
        .map(|(id, sentence)| format!("{id}: {sentence}"));
    assert_eq!(Vec::from_iter(said), [SAID]);
    assert_eq!((report.exit_code(), report.repairs()), (2, false));
    let repaired = block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
    .unwrap();
    assert_eq!(repaired.exit_code(), 2);
    let options = Options {
        force: true,
        ..Options::default()
    };
    let engine = world.engine();
    let forced = Engine { options, ..engine };
    let forced = block_on(forced.plan(&spelter_core::Document::read(&two()).unwrap())).unwrap();
    assert!(forced.render(false).contains(SAID), "{forced}");
    assert!(
        world
            .cloud
            .log()
            .iter()
            .all(|did| !did.starts_with("delete"))
    );

    world.cloud.state().by_hand.clear();
    assert_eq!(drift(&world).exit_code(), 0);
    assert!(world.plan(&two()).unwrap().by_hand.is_empty());
}

#[test]
fn a_deletion_that_the_service_would_refuse_is_refused_before_anything_goes() {
    let world = deployed([found("A policy", true), found("A tag", false)]);
    let refused = world.destroy("unit").unwrap_err().to_string();
    assert!(refused.contains("Main: A policy is there. Spelter does not remove it, and the object cannot be deleted while it is there. To undo it: `remove A policy`"), "{refused}");
    assert!(!refused.contains("A tag"), "{refused}");
    let only = document(json!([widget(
        "Other",
        json!({ "name": "other", "size": 3 })
    )]));
    world.deploy(&only).unwrap_err();
    let replaced = document(json!([
        widget("Main", json!({ "name": "main", "size": 3, "region": "us" })),
        widget("Other", json!({ "name": "other", "size": 3 })),
    ]));
    world.deploy(&replaced).unwrap_err();
    assert_eq!(world.cloud.names(), ["main", "other"]);
    assert_eq!(world.cloud.log(), [] as [String; 0]);

    let nothing_blocks = vec![found("A tag", false)];
    world
        .cloud
        .state()
        .by_hand
        .insert("main".into(), nothing_blocks);
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

#[test]
fn what_could_not_be_looked_for_is_said_and_is_no_drift() {
    let unseen = Unseen {
        what: "policies".into(),
        why: "this identity may not list them".into(),
    };
    let world = deployed([ByHand::Unseen(unseen)]);
    let said = "! Main: Nobody looked for policies: this identity may not list them.";
    assert!(world.plan(&two()).unwrap().render(false).contains(said));
    assert_eq!(drift(&world).exit_code(), 0);
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}
