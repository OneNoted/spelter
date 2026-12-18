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
        "Box: this plan deletes box, which takes box/data with it, and the plan keeps that object as Data: it would call kept what it deletes. Deploy Box saying it is kept on removal first, or deploy Data saying that it may be deleted with whatever it holds first, so that it goes too"
    );
    assert!(world.destroy("unit").is_err());
    // Box is removed and Data still declared.
    assert_eq!(
        said(world.plan(&document(json!([data("retain")])))),
        "Box: this plan deletes box, which takes box/data with it, and the plan declares that object as Data: it would call kept what it deletes. Declare Box again, saying it is kept on removal, and deploy that first, or deploy Data saying that it may be deleted with whatever it holds, then stop declaring it"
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
        "Box: this plan deletes box, which takes box/data at far with it, and the plan declares that object as Data: it would call kept what it deletes. Declare Box again, saying it is kept on removal, and deploy that first, or deploy Data saying that it may be deleted with whatever it holds, then stop declaring it"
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
    let mut outer = boxes("retain");
    outer["resources"][0]["retain"] = json!(false);
    assert_eq!(
        said(world.plan(&outer)),
        "Plan: 1 state change(s)\n\n• Outer (Test.Widget)\n    deleted on removal\n    target \"box\"\n    removing it then also deletes box/inner/files, not declared by this stack, and the data in it\n• Inner (Test.Widget)\n"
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
