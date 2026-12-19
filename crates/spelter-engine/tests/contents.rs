//! What goes with what a plan deletes, decided in four tiers, against a
//! pretend cloud whose containers hold the widgets named under them.
//!
//! What a plan shows is exactly what the deploy deletes: every object that
//! goes is named once, and nothing else goes. Refusal is a narrower guard
//! on top: an object the plan keeps, data without the program's word, and
//! what could not be looked into without it.

mod common;

use std::sync::Arc;

use common::{Far, World, document, widget};
use futures::executor::block_on;
use serde_json::{Value, json};
use spelter_core::Document;
use spelter_engine::{Action, ApproveAll, Gone, Line};

/// A container named `name`: every widget named `{name}/...` goes with it.
fn container(id: &str, name: &str) -> Value {
    widget(id, json!({"name": name, "container": true}))
}

/// `resource` with `word` (`destroy`, `retain` or `protect`) on it.
fn with(mut resource: Value, word: &str) -> Value {
    resource[word] = json!(true);
    resource
}

/// A widget made by hand at `name`, holding `holds` if it holds data.
fn stray(world: &World, name: &str, holds: Option<&str>) {
    world.cloud.insert_foreign(name);
    world.cloud.state().widgets.get_mut(name).unwrap().holds = holds.map(str::to_owned);
}

/// The plan's text, or its refusal's.
fn said(result: spelter_core::Result<spelter_engine::Plan>) -> String {
    match result {
        Ok(plan) => plan.to_string(),
        Err(error) => error.to_string(),
    }
}

/// Destroying the stage plans with a document that declares nothing.
fn destroyed() -> Value {
    document(json!([]))
}

/// The plan of a destroy of the stage.
fn destroy_plan(world: &World) -> spelter_core::Result<spelter_engine::Plan> {
    let mut engine = world.engine();
    engine.options.destroying = true;
    block_on(engine.plan(&Document::read(&destroyed()).unwrap()))
}

/// Tier 1. An object the plan keeps is never deleted with something else,
/// whatever the program said: the plan is refused, naming both, nothing
/// is written, and the advice leads to a plan that is accepted.
#[test]
fn what_the_plan_keeps_refuses_the_deletion_that_takes_it_whatever_the_word() {
    let world = World::new();
    let boxed = with(container("Box", "box"), "destroy");
    let data = |word: &str| with(widget("Data", json!({"name": "box/data"})), word);
    world
        .deploy(&document(json!([boxed.clone(), data("retain")])))
        .unwrap();
    let cloud = world.cloud.names();
    world.cloud.clear_log();

    // Destroying the stage forgets Data and deletes Box, which takes it.
    assert_eq!(
        said(destroy_plan(&world)),
        "Box: this plan deletes box, which takes box/data with it, and the plan keeps that object as Data. Deploy Box saying it is kept on removal first, or deploy Data saying that it may be deleted with whatever it holds first, so that it goes too"
    );
    assert!(world.destroy("unit").is_err());
    // Box is removed and Data still declared.
    assert_eq!(
        said(world.plan(&document(json!([data("retain")])))),
        "Box: this plan deletes box, which takes box/data with it, and the plan declares that object as Data. Declare Box again, saying it is kept on removal, and deploy that first, or deploy Data saying that it may be deleted with whatever it holds, then stop declaring it"
    );
    assert_eq!(world.cloud.names(), cloud);
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());

    // As advised: Data may go. It has a change of its own, and the plan
    // does not name it again under Box.
    world
        .deploy(&document(json!([boxed, data("destroy")])))
        .unwrap();
    assert_eq!(
        said(destroy_plan(&world)),
        "Plan: 2 to delete\n\n- Box (Test.Widget)\n    target \"box\"\n- Data (Test.Widget)\n    target \"box/data\"\n"
    );
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

/// Tier 1 counts every generation the plan keeps, a retired one too: here
/// a replacement that stopped part way moved Data out of the box and left
/// its old object in it, which the destroy forgets.
#[test]
fn a_retired_generation_the_plan_keeps_is_kept() {
    let world = World::new();
    let boxed = with(container("Box", "box"), "destroy");
    let data = |name: &str| with(widget("Data", json!({"name": name})), "retain");
    world
        .deploy(&document(json!([boxed.clone(), data("box/data")])))
        .unwrap();
    world.cloud.fail(&["Data"]);
    assert!(
        world
            .deploy(&document(json!([boxed, data("elsewhere/data")])))
            .is_err()
    );
    world.cloud.fail(&[]);
    let row = world.row("Data").unwrap();
    assert_eq!(row.retired().len(), 1);
    assert_ne!(row.current().instance(), row.retired()[0].instance());

    let refusal = said(destroy_plan(&world));
    assert!(
        refusal.starts_with(
            "Box: this plan deletes box, which takes box/data with it, and the plan keeps that object as Data"
        ),
        "{refusal}"
    );
    assert!(world.cloud.get("box/data").is_some());
}

/// Tier 2. What holds data and the stack does not declare goes only with
/// the program's word on a deletion that takes it. The advice fits the
/// deletion: a destroy of the stage and a removal read state.
#[test]
fn data_the_stack_does_not_declare_goes_only_with_the_word() {
    let world = World::new();
    let boxed = container("Box", "box");
    let other = widget("Other", json!({"name": "other"}));
    world
        .deploy(&document(json!([boxed.clone(), other.clone()])))
        .unwrap();
    stray(&world, "box/files", Some("the data in it"));

    assert_eq!(
        said(destroy_plan(&world)),
        "Box: this plan deletes box, which takes with it box/files (the data in it), which this stack does not declare. Deploy Box saying on it that it may be deleted with whatever it holds, or that it is kept, before destroying the stage: a destroy reads that choice from state"
    );
    assert_eq!(
        said(world.plan(&document(json!([other.clone()])))),
        "Box: this plan deletes box, which takes with it box/files (the data in it), which this stack does not declare. Declare Box again, saying on it that it may be deleted with whatever it holds or that it is kept, and deploy that first: a removal reads that choice from state"
    );
    assert!(world.destroy("unit").is_err());
    assert!(world.cloud.get("box/files").is_some());

    world
        .deploy(&document(json!([with(boxed, "destroy"), other])))
        .unwrap();
    assert_eq!(
        said(destroy_plan(&world)),
        "Plan: 2 to delete\n\n- Box (Test.Widget)\n    target \"box\"\n    this also deletes box/files, not declared by this stack, and the data in it\n- Other (Test.Widget)\n    target \"other\"\n"
    );
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

/// Tier 4. What the stack does not hold and holds no data is named under
/// the change and goes: approving the plan is the consent.
#[test]
fn what_holds_no_data_is_named_and_goes_without_the_word() {
    let world = World::new();
    world
        .deploy(&document(json!([container("Box", "box")])))
        .unwrap();
    stray(&world, "box/note", None);
    assert_eq!(
        said(destroy_plan(&world)),
        "Plan: 1 to delete\n\n- Box (Test.Widget)\n    target \"box\"\n    this also deletes box/note, not declared by this stack\n"
    );
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

/// Tier 3. What could not be looked into goes only with the word, and the
/// plan says what and why. A deletion inside one that has the word needs
/// none of its own: the outer one takes all it would.
#[test]
fn what_could_not_be_looked_into_goes_only_with_the_word() {
    let world = World::new();
    let locked = |word: Option<&str>| {
        let boxed = widget(
            "Box",
            json!({"name": "box", "container": true, "unseen": "the widgets in box/locked"}),
        );
        document(json!([match word {
            Some(word) => with(boxed, word),
            None => boxed,
        }]))
    };
    world.deploy(&locked(None)).unwrap();
    let refusal = said(destroy_plan(&world));
    assert!(
        refusal.starts_with(
            "Box: this plan deletes box, which takes with it what could not be looked into: the widgets in box/locked (this identity may not list them). "
        ),
        "{refusal}"
    );
    world.deploy(&locked(Some("destroy"))).unwrap();
    assert_eq!(
        said(destroy_plan(&world)),
        "Plan: 1 to delete\n\n- Box (Test.Widget)\n    target \"box\"\n    this also deletes what could not be looked into: the widgets in box/locked (this identity may not list them)\n"
    );
    world.destroy("unit").unwrap();

    let world = World::new();
    let boxes = |outer: bool| {
        let mut outer_box = container("Outer", "box");
        outer_box["destroy"] = json!(outer);
        let inner = widget(
            "Inner",
            json!({"name": "box/inner", "container": true, "unseen": "the widgets in box/inner/locked"}),
        );
        document(json!([outer_box, inner]))
    };
    world.deploy(&boxes(false)).unwrap();
    let refusal = said(destroy_plan(&world));
    assert!(
        refusal.starts_with("Inner: this plan deletes box/inner"),
        "{refusal}"
    );
    world.deploy(&boxes(true)).unwrap();
    assert_eq!(
        said(destroy_plan(&world)),
        "Plan: 2 to delete\n\n- Inner (Test.Widget)\n    target \"box/inner\"\n    this also deletes what could not be looked into: the widgets in box/inner/locked (this identity may not list them)\n- Outer (Test.Widget)\n    target \"box\"\n"
    );
    world.destroy("unit").unwrap();
}

/// Each object that goes is named once, under the deletion that takes it
/// most directly, though every deletion that takes it reports it. The word
/// on the outer deletion is enough for data the inner one takes.
#[test]
fn each_object_is_named_once_under_what_takes_it_most_directly() {
    let world = World::new();
    let boxes = |inner_word: bool| {
        let outer = with(container("Outer", "box"), "destroy");
        let mut inner = container("Inner", "box/inner");
        inner["destroy"] = json!(inner_word);
        document(json!([outer, inner]))
    };
    world.deploy(&boxes(false)).unwrap();
    stray(&world, "box/inner/files", Some("the data in it"));
    stray(&world, "box/inner/note", None);
    stray(&world, "box/loose", None);
    let expected = "Plan: 2 to delete\n\n- Inner (Test.Widget)\n    target \"box/inner\"\n    this also deletes box/inner/files, not declared by this stack, and the data in it\n    this also deletes box/inner/note, not declared by this stack\n- Outer (Test.Widget)\n    target \"box\"\n    this also deletes box/loose, not declared by this stack\n";
    assert_eq!(said(destroy_plan(&world)), expected);
    world.deploy(&boxes(true)).unwrap();
    assert_eq!(said(destroy_plan(&world)), expected);
    let plan = destroy_plan(&world).unwrap();
    let named: Vec<&str> = plan
        .changes
        .iter()
        .flat_map(|change| &change.lines)
        .filter_map(|line| match line {
            Line::Goes {
                what: Gone::Object(object),
                ..
            } => Some(object.address.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(named, ["box/inner/files", "box/inner/note", "box/loose"]);
    // Each deletion's check just before it deletes finds what the other
    // named, and lets it go.
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

/// An object that goes is matched at its own destination when its provider
/// gives one, and at the destination of what it goes with otherwise.
#[test]
fn what_goes_is_matched_at_its_own_destination() {
    let mut world = World::new();
    world.providers.insert(
        "Test.Far",
        Some("test-cloud"),
        Arc::new(Far(world.cloud.clone())),
    );
    let far = |far: bool| {
        let mut boxed = with(container("Box", "box"), "destroy");
        boxed["props"]["far"] = json!(far);
        boxed
    };
    let data = with(
        json!({"id": "Data", "type": "Test.Far", "props": {"name": "box/data"}}),
        "retain",
    );
    world
        .deploy(&document(json!([far(true), data.clone()])))
        .unwrap();
    assert_eq!(
        said(world.plan(&document(json!([data.clone()])))),
        "Box: this plan deletes box, which takes box/data at far with it, and the plan declares that object as Data. Declare Box again, saying it is kept on removal, and deploy that first, or deploy Data saying that it may be deleted with whatever it holds, then stop declaring it"
    );
    // Said to be at the box's own destination, the same address is another
    // object: not the one Data keeps far away.
    world
        .deploy(&document(json!([far(false), data.clone()])))
        .unwrap();
    assert_eq!(
        said(world.plan(&document(json!([data])))),
        "Plan: 1 to delete\n\n• Data (Test.Far)\n    destination far\n- Box (Test.Widget)\n    target \"box\"\n    this also deletes box/data, not declared by this stack\n"
    );
}

/// Whose word counts. A replacement's old object goes by the program's
/// word now, since it still declares the resource; a removal and a stage
/// destroy go by state's, since the program no longer says. Advice fits
/// each: a replacement that takes its old object's place cannot keep it.
#[test]
fn a_replacement_asks_the_program_and_a_removal_asks_state() {
    let world = World::new();
    let boxed = |name: &str, word: Option<&str>| {
        let boxed = container("Box", name);
        let boxed = match word {
            Some(word) => with(boxed, word),
            None => boxed,
        };
        document(json!([boxed]))
    };
    world.deploy(&boxed("box", None)).unwrap();
    stray(&world, "box/files", Some("the data in it"));

    // Replaced, without the word now: refused, though keeping the old
    // object is a way.
    assert_eq!(
        said(world.plan(&boxed("box2", None))),
        "Box: this plan deletes box, which takes with it box/files (the data in it), which this stack does not declare. Say on Box that the object it replaces may be deleted with whatever it holds, or that it is kept"
    );
    // The program says it now; state does not yet. The program counts.
    let plan = world.plan(&boxed("box2", Some("destroy"))).unwrap();
    let change = plan.change("Box").unwrap();
    assert_eq!(change.action, Action::Replace);
    assert!(
        plan.to_string().contains(
            "    this also deletes box/files, not declared by this stack, and the data in it\n"
        ),
        "{plan}"
    );

    // State says it, the program no longer does: the program counts.
    world.deploy(&boxed("box", Some("destroy"))).unwrap();
    assert!(said(world.plan(&boxed("box2", None))).starts_with("Box: this plan deletes box"));
    // A removal reads state.
    let plan = said(world.plan(&document(json!([widget("Other", json!({}))]))));
    assert!(plan.contains("this also deletes box/files"), "{plan}");

    // State does not say it: a removal is refused, whatever the program
    // would say now.
    world.deploy(&boxed("box", None)).unwrap();
    let refusal = said(world.plan(&document(json!([widget("Other", json!({}))]))));
    assert!(
        refusal.ends_with("Declare Box again, saying on it that it may be deleted with whatever it holds or that it is kept, and deploy that first: a removal reads that choice from state"),
        "{refusal}"
    );

    // A replacement that takes its old object's place cannot keep it, and
    // the advice does not offer that.
    world.cloud.state().delete_first = true;
    let refusal = said(world.plan(&document(json!([widget(
        "Box",
        json!({"name": "box", "container": true, "region": "us"})
    )]))));
    assert!(
        refusal.ends_with(
            "Say on Box that the object it replaces may be deleted with whatever it holds"
        ),
        "{refusal}"
    );
}

/// A plan that only changes what a later removal does says what that
/// removal will do, rightly: what this plan deletes itself is gone by
/// then, the word another resource will carry at a destroy counts, and
/// what a partial deploy leaves alone goes by its own word.
#[test]
fn a_plan_says_rightly_what_a_later_removal_will_do() {
    // The word another resource will carry.
    let world = World::new();
    let boxes = |outer: &str| {
        let outer = with(container("Outer", "box"), outer);
        let inner = with(container("Inner", "box/inner"), "destroy");
        document(json!([outer, inner]))
    };
    world.deploy(&boxes("retain")).unwrap();
    stray(&world, "box/inner/files", Some("the data in it"));
    stray(&world, "box/loose", None);
    let mut outer = boxes("retain");
    outer["resources"][0]["retain"] = json!(false);
    // The files go with Inner, which takes them most directly and says the
    // word: the destroy names them there, and so does what foretells it.
    assert_eq!(
        said(world.plan(&outer)),
        "Plan: 1 state change(s)\n\n• Outer (Test.Widget)\n    deleted on removal\n    target \"box\"\n    removing it then also deletes box/loose, not declared by this stack\n• Inner (Test.Widget)\n"
    );
    let mut engine = world.engine();
    engine.options.destroying = true;
    let destroy = block_on(engine.plan(&Document::read(&destroyed()).unwrap()));
    let destroy = said(destroy);
    assert!(
        destroy.contains(
            "- Inner (Test.Widget)\n    target \"box/inner\"\n    this also deletes box/inner/files"
        ),
        "{destroy}"
    );
    world.deploy(&outer).unwrap();
    // As foretold: the destroy goes through.
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());

    // What this plan deletes itself.
    let world = World::new();
    world.deploy(&boxes("retain")).unwrap();
    stray(&world, "box/inner/files", Some("the data in it"));
    let alone = document(json!([container("Outer", "box")]));
    assert_eq!(
        said(world.plan(&alone)),
        "Plan: 1 to delete, 1 state change(s)\n\n• Outer (Test.Widget)\n    deleted on removal\n    target \"box\"\n- Inner (Test.Widget)\n    target \"box/inner\"\n    this also deletes box/inner/files, not declared by this stack, and the data in it\n"
    );

    // What a partial deploy leaves alone goes by its own word.
    for (word, refused) in [("destroy", false), ("retain", true)] {
        let mut world = World::new();
        let full = document(json!([
            with(container("Box", "box"), "retain"),
            with(widget("Data", json!({"name": "box/data"})), word),
        ]));
        world.deploy(&full).unwrap();
        let mut changed = full.clone();
        changed["resources"][0]["retain"] = json!(false);
        let mut doc = Document::read(&changed).unwrap();
        world.options.selection =
            spelter_engine::Selection::project(&mut doc, &["Box".to_owned()], &[]).unwrap();
        let text = block_on(world.engine().plan(&doc)).unwrap().to_string();
        let line = "    removing it then is refused: it would also delete box/data, which this stack keeps as Data\n";
        assert_eq!(text.contains(line), refused, "{word}: {text}");
        assert!(
            !text.contains("removing it then also deletes"),
            "{word}: {text}"
        );
    }
}

/// What a saved plan and the check just before a deletion compare is what
/// goes, by address, and what could not be looked into, by what it is: a
/// read that gives another reason for the same thing applies as reviewed,
/// and an object that appears after the review is refused, with nothing
/// deleted.
#[test]
fn a_deletion_takes_only_what_the_review_showed() {
    let world = World::new();
    world.deploy(&document(json!([boxed_again()]))).unwrap();
    let empty = Document::read(&destroyed()).unwrap();
    let (_, saved) = block_on(world.engine().save(&empty)).unwrap();
    let plan = destroy_plan(&world).unwrap();

    world.cloud.insert_foreign("box/late");
    let error = block_on(world.engine().apply_saved(&saved, saved.digest(), false))
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "Box would now also delete box/late, which the review did not show. Plan again"
    );
    let error = block_on(world.engine().apply(plan, &ApproveAll))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            "deleting box would now also delete box/late, which the plan did not show. Plan again"
        ),
        "{error}"
    );
    assert!(world.cloud.get("box").is_some() && world.cloud.get("box/late").is_some());

    // The same thing could not be looked into, for another reason, and the
    // late object is gone again.
    let world = World::new();
    world.deploy(&document(json!([boxed_again()]))).unwrap();
    let (_, saved) = block_on(world.engine().save(&empty)).unwrap();
    world.cloud.state().why = Some("the API server was busy".into());
    block_on(world.engine().apply_saved(&saved, saved.digest(), false)).unwrap();
    assert!(world.cloud.names().is_empty());
}

fn boxed_again() -> Value {
    with(
        widget(
            "Box",
            json!({"name": "box", "container": true, "unseen": "the widgets in box/locked"}),
        ),
        "destroy",
    )
}

/// What a later destroy will do, foretold under a resource whose removal
/// this plan changes, as text: the lines that start "removing it then".
fn foretold(world: &World, document: &Value, id: &str) -> Vec<String> {
    let plan = world.plan(document).unwrap();
    plan.change(id)
        .unwrap()
        .render(false)
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("removing it then"))
        .map(str::to_owned)
        .collect()
}

/// An update can delete: a provider says so in its forecast, and the plan
/// decides it as it decides a deletion, by the word the program says now.
/// Data needs the word; with it, what goes is named under the update and
/// goes, and the object updated stays. An update that has the service
/// delete the object itself, which the program still declares, is refused
/// with the word or without.
#[test]
fn an_update_that_deletes_is_decided_as_a_deletion() {
    let world = World::new();
    let set = |size: u64, word: Option<&str>| {
        let set = widget("Set", json!({"name": "set", "size": size}));
        document(json!([match word {
            Some(word) => with(set, word),
            None => set,
        }]))
    };
    world.deploy(&set(2, None)).unwrap();
    stray(&world, "set-claim-1", Some("the data in its volume"));
    world
        .cloud
        .state()
        .takes
        .insert("set".into(), vec!["set".into(), "set-claim-1".into()]);
    for word in [None, Some("destroy")] {
        let refused = said(world.plan(&set(1, word)));
        assert_eq!(
            refused
                .lines()
                .find(|line| line.contains("would delete the object")),
            Some(
                "Set: this plan updates set but would delete the object it declares as Set. Change Set so that it leaves the object in place, or stop declaring Set, so that it goes too"
            ),
            "{refused}"
        );
    }
    world
        .cloud
        .state()
        .takes
        .insert("set".into(), vec!["set-claim-1".into()]);
    assert_eq!(
        said(world.plan(&set(1, None))),
        "Set: this plan updates set, which takes with it set-claim-1 (the data in its volume), which this stack does not declare. Say on Set that this write may delete what goes with it, or change the declaration to keep it"
    );
    assert!(world.cloud.get("set-claim-1").is_some());
    let plan = said(world.plan(&set(1, Some("destroy"))));
    assert!(
        plan.contains("~ Set (Test.Widget)\n")
            && plan.contains(
                "    this also deletes set-claim-1, not declared by this stack, and the data in its volume\n"
            )
            && !plan.contains("this also deletes set,"),
        "{plan}"
    );
    world.deploy(&set(1, Some("destroy"))).unwrap();
    assert!(world.cloud.get("set-claim-1").is_none() && world.cloud.get("set").is_some());
}

/// What an update takes is asked again just before the update: an object
/// that appears in between stops it, before anything is written.
#[test]
fn an_update_takes_only_what_the_plan_showed() {
    let world = World::new();
    let set = |size: u64| {
        document(json!([with(
            widget("Set", json!({"name": "set", "size": size})),
            "destroy"
        )]))
    };
    world.deploy(&set(3)).unwrap();
    stray(&world, "set-claim-2", None);
    world
        .cloud
        .state()
        .takes
        .insert("set".into(), vec!["set-claim-2".into()]);
    let plan = world.plan(&set(1)).unwrap();
    stray(&world, "set-claim-1", None);
    world.cloud.state().takes.insert(
        "set".into(),
        vec!["set-claim-1".into(), "set-claim-2".into()],
    );
    let error = block_on(world.engine().apply(plan, &ApproveAll))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            "updating set would now also delete set-claim-1, which the plan did not show. Plan again"
        ),
        "{error}"
    );
    assert_eq!(world.cloud.get("set").unwrap().size, 3);
    assert!(world.cloud.get("set-claim-1").is_some() && world.cloud.get("set-claim-2").is_some());
}

/// An object that goes with two others goes only when both go: removing
/// one names nothing and leaves it, and removing the other then names it
/// and deletes it.
#[test]
fn what_goes_with_two_goes_only_with_both() {
    let world = World::new();
    let a = with(container("A", "a"), "destroy");
    let b = with(container("B", "b"), "destroy");
    world.deploy(&document(json!([a, b.clone()]))).unwrap();
    stray(&world, "a/shared", None);
    world
        .cloud
        .state()
        .widgets
        .get_mut("a/shared")
        .unwrap()
        .with = vec!["b".into()];
    world
        .cloud
        .state()
        .extra
        .insert("b".into(), vec!["a/shared".into()]);
    let plan = said(world.plan(&document(json!([b.clone()]))));
    assert!(!plan.contains("a/shared"), "{plan}");
    world.deploy(&document(json!([b]))).unwrap();
    assert!(world.cloud.get("a/shared").is_some());
    world
        .cloud
        .state()
        .widgets
        .get_mut("a/shared")
        .unwrap()
        .with = Vec::new();
    let plan = said(destroy_plan(&world));
    assert!(
        plan.contains("this also deletes a/shared, not declared by this stack"),
        "{plan}"
    );
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

/// A deletion that waits for an object the plan does not delete would wait
/// for ever: refused while planning, naming it. Deleted in the same plan,
/// it goes.
#[test]
fn a_deletion_that_would_wait_for_ever_is_refused() {
    let world = World::new();
    let disk = with(widget("Disk", json!({"name": "disk"})), "destroy");
    let claim = with(widget("Claim", json!({"name": "claim"})), "destroy");
    world
        .deploy(&document(json!([disk, claim.clone()])))
        .unwrap();
    world
        .cloud
        .state()
        .waits
        .insert("disk".into(), vec!["claim".into()]);
    assert_eq!(
        said(world.plan(&document(json!([claim])))),
        "Disk: disk cannot be deleted while claim is still there. Delete it in the same plan, or keep Disk"
    );
    assert!(destroy_plan(&world).is_ok());
    world.destroy("unit").unwrap();
}

/// A deletion whose provider leaves what it could not look into says so,
/// and needs no word: only what is named goes.
#[test]
fn what_stays_unseen_is_said_and_needs_no_word() {
    let world = World::new();
    world
        .deploy(&document(json!([widget(
            "Box",
            json!({"name": "box", "container": true, "spared": "the widgets in box/locked"})
        )])))
        .unwrap();
    stray(&world, "box/note", None);
    assert_eq!(
        said(destroy_plan(&world)),
        "Plan: 1 to delete\n\n- Box (Test.Widget)\n    target \"box\"\n    this also deletes box/note, not declared by this stack\n    only what is named goes with it, and what could not be looked into stays: the widgets in box/locked (this identity may not list them)\n"
    );
    world.destroy("unit").unwrap();
}

/// A saved plan applies though it deletes less than its review showed: an
/// object the review named is gone already. Never more.
#[test]
fn a_saved_plan_takes_less_than_it_showed_but_never_more() {
    let world = World::new();
    world
        .deploy(&document(json!([container("Box", "box")])))
        .unwrap();
    stray(&world, "box/early", None);
    let empty = Document::read(&destroyed()).unwrap();
    let mut engine = world.engine();
    engine.options.destroying = true;
    let (_, saved) = block_on(engine.save(&empty)).unwrap();
    world.cloud.state().widgets.remove("box/early");
    block_on(world.engine().apply_saved(&saved, saved.digest(), false)).unwrap();
    assert!(world.cloud.names().is_empty());
}

/// A saved destroy is applied as a destroy: what a refusal then advises
/// is what to do before destroying the stage, not before a removal.
#[test]
fn a_saved_destroy_is_applied_as_a_destroy() {
    let world = World::new();
    world
        .deploy(&document(json!([container("Box", "box")])))
        .unwrap();
    let empty = Document::read(&destroyed()).unwrap();
    let mut engine = world.engine();
    engine.options.destroying = true;
    let (_, saved) = block_on(engine.save(&empty)).unwrap();
    stray(&world, "box/files", Some("the data in it"));
    let error = block_on(world.engine().apply_saved(&saved, saved.digest(), false))
        .unwrap_err()
        .to_string();
    assert!(
        error.ends_with("before destroying the stage: a destroy reads that choice from state"),
        "{error}"
    );
    assert!(world.cloud.get("box").is_some());
}

/// What a later destroy will do is foretold as the destroy would decide
/// it: a protected resource is refused in the same words, inside the
/// resource or itself, also when a partial deploy leaves it alone; a
/// refusal is said alone, never beside what would go.
#[test]
fn a_later_destroy_is_foretold_in_its_own_words() {
    let protected = "cannot delete a protected resource";
    // The resource itself is protected.
    let world = World::new();
    world
        .deploy(&document(json!([with(container("Box", "box"), "retain")])))
        .unwrap();
    let guarded = document(json!([with(container("Box", "box"), "protect")]));
    assert_eq!(
        foretold(&world, &guarded, "Box"),
        [format!("removing it then is refused: Box: {protected}")]
    );
    world.deploy(&guarded).unwrap();
    let refusal = said(destroy_plan(&world));
    assert!(
        refusal.starts_with(&format!("Box: {protected}")),
        "{refusal}"
    );

    // What is in it is protected, declared now or left alone by a
    // partial deploy.
    for partial in [false, true] {
        let mut world = World::new();
        let data = with(widget("Data", json!({"name": "box/data"})), "protect");
        let full = document(json!([with(container("Box", "box"), "retain"), data]));
        world.deploy(&full).unwrap();
        stray(&world, "box/loose", None);
        let mut changed = full.clone();
        changed["resources"][0]["retain"] = json!(false);
        let text = if partial {
            let mut doc = Document::read(&changed).unwrap();
            world.options.selection =
                spelter_engine::Selection::project(&mut doc, &["Box".to_owned()], &[]).unwrap();
            block_on(world.engine().plan(&doc)).unwrap().to_string()
        } else {
            world.plan(&changed).unwrap().to_string()
        };
        assert!(
            text.contains(&format!(
                "    removing it then is refused: Data: {protected}\n"
            )),
            "{partial}: {text}"
        );
        // Refused, so what would go with it is not said beside it.
        assert!(
            !text.contains("removing it then also deletes"),
            "{partial}: {text}"
        );
    }
}

/// What could not be looked into is covered by the word alone: foretold as
/// a refusal without it, and as what goes with it.
#[test]
fn a_later_destroy_needs_the_word_for_what_could_not_be_looked_into() {
    let world = World::new();
    let boxed = |word: &str| {
        document(json!([with(
            widget(
                "Box",
                json!({"name": "box", "container": true, "unseen": "the widgets in box/locked"})
            ),
            word
        )]))
    };
    world.deploy(&boxed("retain")).unwrap();
    let mut plain = boxed("retain");
    plain["resources"][0]["retain"] = json!(false);
    assert_eq!(
        foretold(&world, &plain, "Box"),
        [
            "removing it then is refused without the program's word: it would also delete what could not be looked into: the widgets in box/locked (this identity may not list them)"
        ]
    );
    assert_eq!(
        foretold(&world, &boxed("destroy"), "Box"),
        [
            "removing it then also deletes what could not be looked into: the widgets in box/locked (this identity may not list them)"
        ]
    );
}

/// Two resources inside each other both change their removal: what is in
/// the inner one is foretold once, under it.
#[test]
fn a_later_destroy_names_each_object_once() {
    let world = World::new();
    let boxes = |word: &str| {
        document(json!([
            with(container("Outer", "box"), word),
            with(container("Inner", "box/inner"), word)
        ]))
    };
    world.deploy(&boxes("retain")).unwrap();
    stray(&world, "box/inner/note", None);
    let text = said(world.plan(&boxes("destroy")));
    assert_eq!(
        text.matches("removing it then also deletes box/inner/note")
            .count(),
        1,
        "{text}"
    );
    let plan = world.plan(&boxes("destroy")).unwrap();
    assert!(
        plan.change("Inner")
            .unwrap()
            .render(false)
            .contains("removing it then also deletes box/inner/note")
    );
}

/// A replacement that also changes its removal foretells nothing: the
/// object a later removal would delete does not exist yet, though the old
/// one at the same address holds what it would take.
#[test]
fn a_replacement_foretells_nothing() {
    let world = World::new();
    let boxed = |region: &str, word: &str| {
        let boxed = widget(
            "Box",
            json!({"name": "box", "container": true, "region": region}),
        );
        document(json!([if word.is_empty() {
            boxed
        } else {
            with(boxed, word)
        }]))
    };
    world.deploy(&boxed("eu", "")).unwrap();
    stray(&world, "box/loose", None);
    world.cloud.state().delete_first = true;
    let plan = world.plan(&boxed("us", "destroy")).unwrap();
    assert_eq!(plan.change("Box").unwrap().action, Action::Replace);
    assert!(!plan.to_string().contains("removing it then"), "{plan}");
}

/// The word another resource carries counts in what is foretold: data in
/// a resource that goes inside one whose destroy has the word goes with
/// that one, and the later removal is not refused for it.
#[test]
fn a_later_destroy_counts_the_word_of_what_it_goes_with() {
    let world = World::new();
    let boxes = |inner: &str| {
        document(json!([
            with(container("Outer", "box"), "destroy"),
            with(container("Inner", "box/inner"), inner)
        ]))
    };
    world.deploy(&boxes("retain")).unwrap();
    stray(&world, "box/inner/files", Some("the data in it"));
    let mut plain = boxes("retain");
    plain["resources"][1]["retain"] = json!(false);
    assert_eq!(
        foretold(&world, &plain, "Inner"),
        [
            "removing it then also deletes box/inner/files, not declared by this stack, and the data in it"
        ]
    );
}

/// What could not be looked into, reported by an inner deletion without
/// the word and an outer one with it, is said under the one that has the
/// word.
#[test]
fn what_could_not_be_looked_into_is_said_under_the_word() {
    let world = World::new();
    let locked = json!("the widgets in box/locked");
    let outer = with(
        widget(
            "Outer",
            json!({"name": "box", "container": true, "unseen": locked}),
        ),
        "destroy",
    );
    let inner = widget(
        "Inner",
        json!({"name": "box/inner", "container": true, "unseen": locked}),
    );
    world.deploy(&document(json!([outer, inner]))).unwrap();
    let plan = destroy_plan(&world).unwrap();
    let under = |id: &str| plan.change(id).unwrap().render(false);
    assert!(
        under("Outer").contains("what could not be looked into"),
        "{plan}"
    );
    assert!(
        !under("Inner").contains("what could not be looked into"),
        "{plan}"
    );
}

/// An object at the destination of what it goes with is said without a
/// destination; one elsewhere, with its own.
#[test]
fn a_destination_is_said_only_where_it_differs() {
    let world = World::new();
    world.cloud.state().destination = Some("here".into());
    world
        .deploy(&document(json!([container("Box", "box")])))
        .unwrap();
    stray(&world, "box/note", None);
    let plan = destroy_plan(&world).unwrap();
    let json = serde_json::to_value(&plan).unwrap();
    assert!(!plan.to_string().contains(" at here"), "{plan}");
    assert!(
        !json.to_string().contains("\"destination\":\"here\"}"),
        "{json}"
    );
}

/// What the plan retains is never taken by a deletion it did not show
/// taking it, though the plan names its address as kept.
#[test]
fn a_retained_object_is_not_taken_by_a_late_deletion() {
    let world = World::new();
    world
        .deploy(&document(json!([
            with(container("Box", "box"), "destroy"),
            with(widget("Data", json!({"name": "elsewhere/data"})), "retain")
        ])))
        .unwrap();
    let plan = destroy_plan(&world).unwrap();
    world
        .cloud
        .state()
        .extra
        .insert("box".into(), vec!["elsewhere/data".into()]);
    let error = block_on(world.engine().apply(plan, &ApproveAll))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("deleting box would now also delete elsewhere/data"),
        "{error}"
    );
    assert!(world.cloud.get("elsewhere/data").is_some());
}

/// Many objects of one kind are counted in the plan's text beyond a
/// handful; the plan as data names every one.
#[test]
fn many_objects_of_one_kind_are_counted() {
    let world = World::new();
    world
        .deploy(&document(json!([container("Box", "box")])))
        .unwrap();
    for i in 0..9 {
        let name = format!("box/s{i}");
        stray(&world, &name, None);
        world.cloud.state().widgets.get_mut(&name).unwrap().kind = Some("core/Secret".into());
    }
    let plan = destroy_plan(&world).unwrap();
    let text = plan.to_string();
    assert_eq!(text.matches("this also deletes box/s").count(), 5, "{text}");
    assert!(
        text.contains("this also deletes 4 more core/Secret, not declared by this stack; the plan as data names every one"),
        "{text}"
    );
    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(json.to_string().matches("\"address\":\"box/s").count(), 9);
}

/// A deletion that lets go of an object another deletion takes goes
/// first: the object goes only once both are gone, and the one that takes
/// it can only take it last. Here the box takes box/shared, which the
/// other widget also holds but does not take with it, so the other goes
/// first, and the plan says so.
#[test]
fn a_deletion_that_lets_go_goes_first() {
    let world = World::new();
    let boxed = with(container("Box", "box"), "destroy");
    let other = with(widget("Other", json!({"name": "other"})), "destroy");
    world.deploy(&document(json!([boxed, other]))).unwrap();
    stray(&world, "box/shared", None);
    world
        .cloud
        .state()
        .widgets
        .get_mut("box/shared")
        .unwrap()
        .with = vec!["other".into()];
    let plan = destroy_plan(&world).unwrap();
    let change = plan.change("Box").unwrap();
    assert_eq!(change.after, ["Other"]);
    assert!(
        plan.to_string()
            .contains("box/shared can be deleted only after Other no longer owns it"),
        "{plan}"
    );
    assert!(
        plan.to_string()
            .contains("this also deletes box/shared, not declared by this stack"),
        "{plan}"
    );
    world.cloud.clear_log();
    world.destroy("unit").unwrap();
    let log = world.cloud.log();
    let at = |id: &str| log.iter().position(|line| *line == format!("delete {id}"));
    assert!(at("Other") < at("Box"), "{log:?}");
    assert!(world.cloud.names().is_empty(), "{:?}", world.cloud.names());
}

/// An object another stack holds is never deleted with this one's, with
/// the program's word or without, and a later destroy is said to be
/// refused for it.
#[test]
fn what_another_stack_holds_is_never_taken() {
    let world = World::new();
    world
        .deploy(&document(json!([with(container("Box", "box"), "destroy")])))
        .unwrap();
    stray(&world, "box/theirs", None);
    world
        .cloud
        .state()
        .held
        .insert("box/theirs".into(), "stack shop, stage prod".into());
    assert_eq!(
        said(destroy_plan(&world)),
        "Box: this plan deletes box, which takes box/theirs with it, and that object is held by stack shop, stage prod: Spelter deletes nothing another stack holds, with the program's word or without. Delete it from that stack first, or keep Box"
    );
    assert!(world.cloud.get("box/theirs").is_some());
    let foretold = foretold(
        &World::on(world.cloud.clone(), world.state.clone()),
        &document(json!([with(container("Box", "box"), "destroy")])),
        "Box",
    );
    assert!(foretold.is_empty(), "{foretold:?}");
}

/// What acts on a declared object as it goes is named under its removal
/// and refuses nothing; what acts on an object that goes along with
/// another could not be looked into, and needs the word on a deletion
/// that takes it. The word on the inner object covers what is said about
/// it when the plan deletes it itself.
#[test]
fn a_controller_that_acts_is_named_on_its_own_object_and_unseen_on_another() {
    let world = World::new();
    world
        .deploy(&document(json!([container("Box", "box")])))
        .unwrap();
    world
        .cloud
        .state()
        .acts
        .insert("box".into(), vec!["finalizer example.org/drop".into()]);
    let plan = said(world.plan(&document(json!([]))));
    assert!(
        plan.contains(
            "deletion triggers finalizer example.org/drop. What its controller then does is outside this plan"
        ),
        "{plan}"
    );
    world.cloud.state().acts.clear();

    stray(&world, "box/inner", None);
    world.cloud.state().acts.insert(
        "box/inner".into(),
        vec!["finalizer example.org/drop".into()],
    );
    assert_eq!(
        said(world.plan(&document(json!([])))),
        "Box: this plan deletes box, which takes with it what could not be looked into: what the controller of finalizer example.org/drop does when box/inner goes (a controller acts on the object as it goes, and no plan can see what that does). Declare Box again, saying on it that it may be deleted with whatever it holds or that it is kept, and deploy that first: a removal reads that choice from state"
    );
    // Declared and deleted by the plan itself, with the word on it: its
    // own removal names the controller, and the box needs no word for it.
    let inner = with(widget("Inner", json!({"name": "box/inner"})), "destroy");
    let world = World::new();
    world
        .deploy(&document(json!([container("Box", "box"), inner])))
        .unwrap();
    world.cloud.state().acts.insert(
        "box/inner".into(),
        vec!["finalizer example.org/drop".into()],
    );
    let plan = said(destroy_plan(&world));
    assert!(
        plan.contains("- Inner (Test.Widget)")
            && plan.contains(
                "deletion triggers finalizer example.org/drop. What its controller then does is outside this plan"
            )
            && !plan.contains("could not be looked into"),
        "{plan}"
    );
}

/// A deletion's own object may report a loss of its own, decided like any
/// other: refused without the word, said with it.
#[test]
fn a_deletion_that_loses_data_of_its_own_needs_the_word() {
    let world = World::new();
    let disk = |word: Option<&str>| {
        let disk = widget("Disk", json!({"name": "disk"}));
        document(json!([match word {
            Some(word) => with(disk, word),
            None => disk,
        }]))
    };
    world.deploy(&disk(None)).unwrap();
    world
        .cloud
        .state()
        .own_loss
        .insert("disk".into(), "the data in it".into());
    assert_eq!(
        said(world.plan(&document(json!([])))),
        "Disk: this plan deletes disk, which takes with it the data in it. Declare Disk again, saying on it that it may be deleted with whatever it holds or that it is kept, and deploy that first: a removal reads that choice from state"
    );
    world.deploy(&disk(Some("destroy"))).unwrap();
    let plan = said(world.plan(&document(json!([]))));
    assert!(
        plan.contains("    this also deletes the data in it\n"),
        "{plan}"
    );
    world.deploy(&document(json!([]))).unwrap();
    assert!(world.cloud.get("disk").is_none());
}

/// Less than the plan showed means gone already, and nothing else: an
/// object the plan named that the deletion no longer takes, and that is
/// still there, stops it, in a saved plan and in a deploy.
#[test]
fn less_than_the_plan_showed_is_refused_unless_gone() {
    let world = World::new();
    world
        .deploy(&document(json!([container("Box", "box")])))
        .unwrap();
    stray(&world, "loose", None);
    world
        .cloud
        .state()
        .extra
        .insert("box".into(), vec!["loose".into()]);
    let empty = Document::read(&destroyed()).unwrap();
    let mut engine = world.engine();
    engine.options.destroying = true;
    let (_, saved) = block_on(engine.save(&empty)).unwrap();
    let plan = destroy_plan(&world).unwrap();
    world.cloud.state().extra.clear();
    let error = block_on(world.engine().apply_saved(&saved, saved.digest(), false))
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "Box would now leave loose, which the review showed going with it. Plan again"
    );
    let error = block_on(world.engine().apply(plan, &ApproveAll))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            "deleting box would now leave loose, which the plan showed going with it. Plan again"
        ),
        "{error}"
    );
    world
        .cloud
        .state()
        .extra
        .insert("box".into(), vec!["loose".into()]);
    let short = destroy_plan(&world).unwrap();
    world.cloud.state().extra.clear();
    world.cloud.state().short_answer = true;
    let error = block_on(world.engine().apply(short, &ApproveAll))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("could not check every object the plan showed going"),
        "{error}"
    );
    assert!(world.cloud.get("box").is_some() && world.cloud.get("loose").is_some());
}

/// The check just before a deletion refuses an object that appeared since
/// the plan, when it would go: that is, when everything it goes with goes,
/// as the plan showed. One that something staying holds back stays, and
/// is not refused.
#[test]
fn an_object_with_several_holders_that_appears_is_refused_only_if_it_goes() {
    for (holder, refused) in [("other", true), ("keeper", false)] {
        let world = World::new();
        let boxed = with(container("Box", "box"), "destroy");
        let other = with(widget("Other", json!({"name": "other"})), "destroy");
        world.deploy(&document(json!([boxed, other]))).unwrap();
        stray(&world, "keeper", None);
        let plan = destroy_plan(&world).unwrap();
        stray(&world, "box/late", None);
        world
            .cloud
            .state()
            .widgets
            .get_mut("box/late")
            .unwrap()
            .with = vec![holder.into()];
        let result = block_on(world.engine().apply(plan, &ApproveAll));
        assert_eq!(result.is_err(), refused, "{holder}: {result:?}");
        if refused {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("would now also delete box/late, which the plan did not show"),
            );
        }
    }
}

/// What an update takes at a destination of its own is shown there, and
/// the check just before the update finds it there.
#[test]
fn what_an_update_takes_is_shown_at_its_destination() {
    let mut world = World::new();
    world.providers.insert(
        "Test.Far",
        Some("test-cloud"),
        Arc::new(Far(world.cloud.clone())),
    );
    let set = |size: u64| {
        document(json!([with(
            json!({"id": "Set", "type": "Test.Far", "props": {"name": "set", "size": size}}),
            "destroy"
        )]))
    };
    world.deploy(&set(2)).unwrap();
    stray(&world, "set-claim-1", None);
    world
        .cloud
        .state()
        .takes
        .insert("set".into(), vec!["set-claim-1".into()]);
    let plan = world.plan(&set(1)).unwrap();
    let change = plan.change("Set").unwrap();
    assert_eq!(change.destination.as_deref(), Some("far"));
    assert!(
        plan.to_string()
            .contains("this also deletes set-claim-1, not declared by this stack"),
        "{plan}"
    );
    block_on(world.engine().apply(plan, &ApproveAll)).unwrap();
    assert!(world.cloud.get("set-claim-1").is_none());
}

/// What holds data is said, never counted away with others of its kind.
#[test]
fn data_is_never_counted() {
    let world = World::new();
    world
        .deploy(&document(json!([with(container("Box", "box"), "destroy")])))
        .unwrap();
    for i in 0..7 {
        let name = format!("box/v{i}");
        stray(&world, &name, Some("the data in it"));
        world.cloud.state().widgets.get_mut(&name).unwrap().kind =
            Some("core/PersistentVolume".into());
    }
    let text = destroy_plan(&world).unwrap().to_string();
    assert_eq!(text.matches("this also deletes box/v").count(), 7, "{text}");
    assert!(!text.contains("more core/PersistentVolume"), "{text}");
}

/// An update that takes only what could not be looked into needs the word
/// as one that takes an object does.
#[test]
fn an_update_that_takes_only_what_could_not_be_looked_into_needs_the_word() {
    let world = World::new();
    let set = |size: u64, word: Option<&str>| {
        let set = widget("Set", json!({"name": "set", "size": size}));
        document(json!([match word {
            Some(word) => with(set, word),
            None => set,
        }]))
    };
    world.deploy(&set(2, None)).unwrap();
    world
        .cloud
        .state()
        .takes_unseen
        .insert("set".into(), vec!["the widgets in set/locked".into()]);
    assert_eq!(
        said(world.plan(&set(1, None))),
        "Set: this plan updates set, which takes with it what could not be looked into: the widgets in set/locked (this identity may not list them). Say on Set that this write may delete what goes with it, or change the declaration to keep it"
    );
    let plan = said(world.plan(&set(1, Some("destroy"))));
    assert!(
        plan.contains("this also deletes what could not be looked into: the widgets in set/locked"),
        "{plan}"
    );
}

/// The provider is told why a replaced object goes: one that makes way
/// for its replacement goes first, and another goes once the replacement
/// is in place.
#[test]
fn a_replacement_tells_the_provider_why_the_old_object_goes() {
    for (first, reason) in [
        (true, spelter_core::DeleteReason::MakingWay),
        (false, spelter_core::DeleteReason::Replaced),
    ] {
        let world = World::new();
        world
            .deploy(&document(json!([widget("Thing", json!({"name": "one"}))])))
            .unwrap();
        world.cloud.state().delete_first = first;
        world.cloud.state().reasons.clear();
        world
            .plan(&document(json!([widget("Thing", json!({"name": "two"}))])))
            .unwrap();
        assert_eq!(
            world.cloud.state().reasons,
            [("one".to_owned(), reason)],
            "delete first: {first}"
        );
    }
}

/// A create can take too: a write that has the service delete something,
/// such as an autoscaler's bound, is decided by the tiers like an update,
/// and asked again just before it is made.
#[test]
fn a_create_that_takes_is_decided_as_an_update() {
    let world = World::new();
    stray(&world, "set-claim-1", Some("the data in it"));
    world
        .cloud
        .state()
        .takes
        .insert("scaler".into(), vec!["set-claim-1".into()]);
    let scaler = widget("Scaler", json!({"name": "scaler"}));
    let refused = said(world.plan(&document(json!([scaler.clone()]))));
    assert!(
        refused.starts_with(
            "Scaler: this plan creates scaler, which takes with it set-claim-1 (the data in it)"
        ),
        "{refused}"
    );
    let plan = world
        .plan(&document(json!([with(scaler.clone(), "destroy")])))
        .unwrap();
    assert!(
        plan.to_string().contains(
            "this also deletes set-claim-1, not declared by this stack, and the data in it"
        ),
        "{plan}"
    );
    stray(&world, "set-claim-2", None);
    world.cloud.state().takes.insert(
        "scaler".into(),
        vec!["set-claim-1".into(), "set-claim-2".into()],
    );
    let error = block_on(world.engine().apply(plan, &ApproveAll))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("would now also delete set-claim-2, which the plan did not show"),
        "{error}"
    );
    assert!(world.cloud.get("scaler").is_none() && world.cloud.get("set-claim-1").is_some());
}

fn resize(size: u64) -> Value {
    document(json!([with(
        widget("Set", json!({"name":"set", "size":size})),
        "destroy"
    )]))
}

#[test]
fn notes_survive_creation_and_adoption() {
    for existing in [false, true] {
        let mut world = World::new();
        if existing {
            stray(&world, "task", None);
            world.options.adopt = true;
        }
        let plan = world
            .plan(&document(json!([widget(
                "Task",
                json!({"name":"task","note":"expires after completion"})
            )])))
            .unwrap();
        let change = plan.change("Task").unwrap();
        assert_eq!(
            change.action,
            if existing {
                Action::Adopt
            } else {
                Action::Create
            }
        );
        assert_eq!(
            change.lines,
            [Line::Note("expires after completion".into())]
        );
    }
}

#[test]
fn a_create_can_request_a_second_look_even_if_nothing_went_at_review() {
    for unknown in [false, true] {
        let world = World::new();
        let plan = world
            .plan(&document(json!([
                widget("Base", json!({"name":"base","unknown":unknown})),
                widget(
                    "Bound",
                    json!({"name":"bound","recheck":true,"label":common::reference("Base","name")})
                )
            ])))
            .unwrap();
        stray(&world, "disk", None);
        world
            .cloud
            .state()
            .takes
            .insert("bound".into(), vec!["disk".into()]);
        let error = block_on(world.engine().apply(plan, &ApproveAll))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("writing bound would now also delete disk"),
            "{error}"
        );
        assert!(world.cloud.get("bound").is_none() && world.cloud.get("disk").is_some());
    }
}

#[test]
fn a_write_cannot_take_another_stacks_object_even_when_adopting_a_replacement() {
    for adopting in [false, true] {
        let mut world = World::new();
        world.deploy(&resize(2)).unwrap();
        if adopting {
            world.cloud.insert_foreign("set");
            world.cloud.state().replaced.insert("set".into());
            world.options.adopt = true;
        }
        stray(&world, "disk", None);
        world
            .cloud
            .state()
            .held
            .insert("disk".into(), "stack other".into());
        world
            .cloud
            .state()
            .takes
            .insert("set".into(), vec!["disk".into()]);
        let error = world.plan(&resize(1)).unwrap_err().to_string();
        assert!(
            error.contains("disk") && error.contains("held by stack other"),
            "{error}"
        );
        if adopting {
            assert!(
                world
                    .cloud
                    .state()
                    .planned_adopting
                    .contains(&"Set".to_owned())
            );
        }
    }
}

#[test]
fn a_write_that_deletes_itself_also_endangers_its_dependents() {
    let world = World::new();
    world.deploy(&resize(2)).unwrap();
    stray(&world, "disk", None);
    world.cloud.state().widgets.get_mut("disk").unwrap().with = vec!["set".into()];
    world
        .cloud
        .state()
        .held
        .insert("disk".into(), "stack other".into());
    world
        .cloud
        .state()
        .takes
        .insert("set".into(), vec!["set".into(), "disk".into()]);
    let error = world.plan(&resize(1)).unwrap_err().to_string();
    assert!(error.contains("held by stack other"), "{error}");
}

#[test]
fn an_update_cannot_start_deleting_its_target_after_review() {
    let world = World::new();
    world.deploy(&resize(2)).unwrap();
    let plan = world.plan(&resize(1)).unwrap();
    world
        .cloud
        .state()
        .takes
        .insert("set".into(), vec!["set".into()]);
    let error = block_on(world.engine().apply(plan, &ApproveAll))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("updating set would now also delete set"),
        "{error}"
    );
    assert!(world.cloud.get("set").is_some());
}

#[test]
fn two_owners_that_both_take_the_child_do_not_wait_for_each_other() {
    let world = World::new();
    world
        .deploy(&document(json!([container("A", "a"), container("B", "b")])))
        .unwrap();
    stray(&world, "shared", None);
    for name in ["a", "b"] {
        world
            .cloud
            .state()
            .extra
            .insert(name.into(), vec!["shared".into()]);
    }
    world.cloud.state().widgets.get_mut("shared").unwrap().with = vec!["a".into(), "b".into()];
    let plan = destroy_plan(&world).unwrap();
    for id in ["A", "B"] {
        assert!(plan.change(id).unwrap().after.is_empty(), "{plan}");
    }
    assert_eq!(
        plan.to_string().matches("this also deletes shared").count(),
        1
    );
}

#[test]
fn every_independent_owner_must_consent_to_a_dependents_finalizer() {
    let world = World::new();
    world
        .deploy(&document(json!([
            with(container("A", "a"), "destroy"),
            container("B", "b")
        ])))
        .unwrap();
    stray(&world, "shared", None);
    for name in ["a", "b"] {
        world
            .cloud
            .state()
            .extra
            .insert(name.into(), vec!["shared".into()]);
    }
    world
        .cloud
        .state()
        .acts
        .insert("shared".into(), vec!["finalizer drop".into()]);
    let error = destroy_plan(&world).unwrap_err().to_string();
    assert!(
        error.contains("B:") && error.contains("finalizer drop"),
        "{error}"
    );
}

#[test]
fn a_new_finalizer_on_a_dependent_stops_the_deletion() {
    let world = World::new();
    world
        .deploy(&document(json!([with(container("A", "a"), "destroy")])))
        .unwrap();
    stray(&world, "a/disk", None);
    let plan = destroy_plan(&world).unwrap();
    world
        .cloud
        .state()
        .acts
        .insert("a/disk".into(), vec!["finalizer drop".into()]);
    let error = block_on(world.engine().apply(plan, &ApproveAll))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("finalizer drop") && error.contains("a/disk"),
        "{error}"
    );
}

#[test]
fn less_on_a_saved_write_means_gone_and_more_includes_unseen() {
    for more in [false, true] {
        let world = World::new();
        world.deploy(&resize(2)).unwrap();
        stray(&world, "disk", None);
        world
            .cloud
            .state()
            .takes
            .insert("set".into(), vec!["disk".into()]);
        let (_, saved) =
            block_on(world.engine().save(&Document::read(&resize(1)).unwrap())).unwrap();
        let expected = if more {
            world
                .cloud
                .state()
                .takes_unseen
                .insert("set".into(), vec!["hidden disks".into()]);
            "would now also delete what could not be looked into: hidden disks"
        } else {
            world.cloud.state().takes.clear();
            "would now leave disk"
        };
        let error = block_on(world.engine().apply_saved(&saved, saved.digest(), false))
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
        assert!(world.cloud.get("disk").is_some());
    }
}

#[test]
fn a_local_absence_never_proves_a_remote_object_gone() {
    let world = World::new();
    world
        .deploy(&document(json!([widget(
            "Box",
            json!({"name":"box","container":true,"far":true})
        )])))
        .unwrap();
    stray(&world, "box/disk", None);
    let empty = Document::read(&destroyed()).unwrap();
    let mut engine = world.engine();
    engine.options.destroying = true;
    let (plan, saved) = block_on(engine.save(&empty)).unwrap();
    world.cloud.state().widgets.remove("box/disk");
    for error in [
        block_on(world.engine().apply_saved(&saved, saved.digest(), false)).unwrap_err(),
        block_on(world.engine().apply(plan, &ApproveAll)).unwrap_err(),
    ] {
        assert!(
            error
                .to_string()
                .contains("would now leave box/disk at far"),
            "{error}"
        );
    }
}

#[test]
fn replacing_a_missing_object_carries_the_create_forecast() {
    let mut world = World::new();
    world.options.force = true;
    let task = document(json!([widget(
        "Task",
        json!({"name":"task","creationNote":"expires after completion"})
    )]));
    world.deploy(&task).unwrap();
    world.cloud.state().widgets.remove("task");
    let plan = world.plan(&task).unwrap();
    let change = plan.change("Task").unwrap();
    assert_eq!(change.action, Action::Create);
    assert_eq!(
        change.lines,
        [Line::Note("expires after completion".into())]
    );
}
