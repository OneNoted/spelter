use crate::common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    Cloud, Meanwhile, World, document, document_with, output, output_text, reference,
    stage_document, widget,
};
use futures::executor::block_on;
use serde_json::{Value, json};
use spelter_core::{Document, ErrorKind};
use spelter_engine::{
    Action, ApproveAll, ApprovePlanned, Disposition, Drift, Gone, Line, LocalState, MemoryState,
    Plan, SavedPlan, StateStore, Status, Step,
};

#[track_caller]
fn assert_destroy_protected(world: &World) {
    let error = world.destroy("unit").unwrap_err().to_string();
    assert!(error.contains("protected"), "{error}");
}

#[test]
fn first_deploy_creates_and_returns_outputs() {
    let world = World::new();
    let app = document_with(
        json!([widget("Main", json!({ "size": 3 }))]),
        json!({ "name": reference("Main", "name"), "size": reference("Main", "size") }),
    );

    let plan = world.plan(&app).unwrap();
    assert_eq!(plan.count(Action::Create), 1);
    assert!(
        world.cloud.names().is_empty(),
        "planning must not touch the cloud"
    );

    let deployment = world.deploy(&app).unwrap();
    let name = output_text(&deployment, "name");
    assert!(
        name.starts_with("test-Main-unit-"),
        "unexpected physical name {name}"
    );
    assert_eq!(output(&deployment, "size"), json!(3));
    assert_eq!(world.cloud.get(&name).unwrap().size, 3);
    assert_eq!(deployment.action("Main"), Some(Action::Create));
    assert_eq!(deployment.resources["Main"]["name"], json!(name));
    assert_eq!(
        world.events(),
        ["started Main Create", "finished Main Create"]
    );
}

#[test]
fn second_deploy_with_no_changes_calls_no_provider() {
    let world = World::new();
    let app = document(json!([widget("Main", json!({ "size": 3 }))]));
    world.deploy(&app).unwrap();
    world.cloud.clear_log();

    assert!(world.plan(&app).unwrap().is_noop());
    let deployment = world.deploy(&app).unwrap();
    assert_eq!(deployment.action("Main"), Some(Action::Noop));
    assert!(
        world.cloud.log().is_empty(),
        "unexpected calls: {:?}",
        world.cloud.log()
    );
}

#[test]
fn a_reference_orders_the_deploy_and_carries_the_value() {
    let world = World::new();
    let app = document_with(
        json!([
            widget(
                "Second",
                json!({
                    "label": { "$concat": ["next to ", reference("later/First", "name")] },
                    "size": { "$call": { "closure": 0, "args": [reference("later/First", "size")] } },
                })
            ),
            widget("later/First", json!({ "size": 7 })),
        ]),
        json!({ "second": reference("Second", "name") }),
    );

    let deployment = world.deploy(&app).unwrap();
    assert_eq!(world.cloud.log(), ["create later/First", "create Second"]);
    let stored = world
        .cloud
        .get(&output_text(&deployment, "second"))
        .unwrap();
    assert_eq!(stored.size, 8);
    assert!(
        stored.label.starts_with("next to test-later-First-unit-"),
        "{}",
        stored.label
    );
}

#[test]
fn a_changed_physical_target_stops_create_update_and_delete_before_writing() {
    let world = World::new();
    let app = |size| document(json!([widget("Main", json!({"size":size,"name":"file"}))]));
    world.cloud.state().namespace = "/one/".into();
    let attempt = |doc: Value| {
        let rows = world.rows("unit");
        let plan = world.plan(&doc).unwrap();
        assert_eq!(
            plan.change("Main").unwrap().target.as_deref(),
            Some("/one/file")
        );
        let moved = Meanwhile(
            |_: &Plan| {
                world.cloud.clear_log();
                world.cloud.state().namespace = "/two/".into();
            },
            true,
        );
        let error = world.deploy_with(&doc, &moved).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Conflict);
        assert!(error.to_string().contains("physical targets changed"));
        assert!(world.cloud.log().is_empty());
        assert_eq!(world.rows("unit"), rows);
        world.cloud.state().namespace = "/one/".into();
    };
    attempt(app(1));
    world.deploy(&app(1)).unwrap();
    attempt(app(2));
    attempt(document(json!([])));
    assert_eq!(world.cloud.get("file").unwrap().size, 1);
}

#[test]
fn create_plans_show_requested_permissions_and_redact_secrets_and_wiring() {
    let world = World::keyed();
    world.secret("TOKEN", "never-print-me");
    let doc = function(json!({
        "read": {
            "capability":"Test.Read", "may":"read", "on":["Notes"],
            "allow":[{"actions":["Put"],"resources":[{"$secret":"TOKEN"}]}],
            "wiring":"never-print-wiring"
        }
    }));
    let plan = world.plan(&doc).unwrap();
    let grant = &plan.change("Api").unwrap().grants[0];
    assert_eq!(
        grant.allow,
        json!([{"actions":["Put"],"resources":["<secret TOKEN>"]}])
    );
    for view in [plan.to_string(), serde_json::to_string(&plan).unwrap()] {
        assert!(view.contains("Put"));
        assert!(!view.contains("never-print"));
        assert!(!view.contains("$sealed"));
    }
}

#[test]
fn a_reviewer_sees_which_secret_and_what_text_it_is_joined_to() {
    let world = World::keyed();
    world.secret("WRITE_TOKEN", "never-print-write");
    world.secret("READ_TOKEN", "never-print-read");
    let given = |action: &str| {
        json!({
            "token": {
                "capability":"Test.Token", "on":[],
                "allow":[{
                    "name":"TOKENS", "actions":[action],
                    "write":{"$secret":"WRITE_TOKEN"},
                    "read":{"$concat":["Bearer ", {"$secret":"READ_TOKEN"}, " for ", reference("Notes", "name")]},
                }],
                "wiring":"TOKENS"
            }
        })
    };
    let plan = world.plan(&function(given("Put"))).unwrap();
    let change = plan.change("Api").unwrap();
    assert_eq!(
        change.grants[0].allow,
        json!([{
            "name":"TOKENS", "actions":["Put"],
            "write":"<secret WRITE_TOKEN>",
            "read":"Bearer <secret READ_TOKEN> for <Notes.name>",
        }])
    );
    let after = change.access.as_ref().unwrap().after.as_ref().unwrap();
    assert_eq!(after.bindings["token"][0]["write"], "<secret WRITE_TOKEN>");
    assert_eq!(
        after.bindings["token"][0]["read"],
        "Bearer <secret READ_TOKEN> for <Notes.name>"
    );
    for view in [plan.to_string(), serde_json::to_string(&plan).unwrap()] {
        assert!(
            view.contains("Bearer <secret READ_TOKEN> for <Notes.name>"),
            "{view}"
        );
        assert!(view.contains("<secret WRITE_TOKEN>"), "{view}");
        assert!(!view.contains("never-print"), "{view}");
    }

    world.deploy(&function(given("Put"))).unwrap();
    assert!(world.plan(&function(given("Put"))).unwrap().is_noop());
    let plan = world.plan(&function(given("Get"))).unwrap();
    let grant = &plan.change("Api").unwrap().grants[0];
    let previous = grant.previous_allow.as_ref().unwrap();
    assert_eq!(previous[0]["write"], "<secret WRITE_TOKEN>");
    assert_eq!(
        previous[0]["read"],
        "Bearer <secret READ_TOKEN> for <Notes.name>"
    );
    assert!(!plan.to_string().contains("never-print"));
}

#[test]
fn permissions_compare_the_text_around_a_secret_but_not_its_value() {
    let world = World::keyed();
    let service = |prefix: &str| {
        document(json!([{"id":"Api","type":"Test.Func","props":{},"given":{
            "token":{"capability":"Test.Token","on":[],"wiring":"AUTH",
                "allow":[{"auth":{"$concat":[prefix,{"$secret":"TOKEN"}]}}]}
        }}]))
    };
    let permissions = |app: &Value| {
        let doc = Document::read(app).unwrap();
        block_on(world.engine().save(&doc))
            .unwrap()
            .1
            .permissions()
            .unwrap()
    };
    let bearer = service("Bearer ");
    let basic = service("Basic ");
    world.secret("TOKEN", "never-print");
    world.deploy(&bearer).unwrap();
    block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
    .unwrap();
    assert!(world.plan(&bearer).unwrap().is_noop());
    let allowed = permissions(&bearer);
    world.secret("TOKEN", "rotated-material");
    let rotated = world.plan(&bearer).unwrap();
    assert!(rotated.change("Api").unwrap().access.is_none());
    permissions(&bearer).check(&allowed).unwrap();
    let changed = world.plan(&basic).unwrap();
    let access = changed.change("Api").unwrap().access.as_ref().unwrap();
    assert!(access.requires_review);
    assert_eq!(
        access.before.as_ref().unwrap().bindings["token"][0]["auth"],
        "Bearer <secret TOKEN>"
    );
    assert_eq!(
        access.after.as_ref().unwrap().bindings["token"][0]["auth"],
        "Basic <secret TOKEN>"
    );
    let requested = permissions(&basic);
    assert!(requested.check(&allowed).is_err());
    let module = requested.lean_module().unwrap();
    assert!(module.contains("Basic <secret TOKEN>") && !module.contains("rotated-material"));
    world.deploy(&basic).unwrap();
    assert!(world.plan(&basic).unwrap().is_noop());
    let mut old = json!(world.row("Api").unwrap());
    assert!(
        old["current"]
            .as_object_mut()
            .unwrap()
            .remove("permission_text")
            .is_some()
    );
    let row = serde_json::from_value(old).unwrap();
    block_on(
        block_on(world.state.lock("test", "unit"))
            .unwrap()
            .put(&row),
    )
    .unwrap();
    let again = world.plan(&basic).unwrap();
    assert!(
        again
            .to_string()
            .contains("previous permission text was not recorded"),
        "{again}"
    );
    let access = again.change("Api").unwrap().access.as_ref().unwrap();
    assert!(access.requires_review);
    assert_eq!(
        access.before.as_ref().unwrap().bindings["token"][0]["auth"],
        "<secret TOKEN> (text was not recorded)"
    );
    world.deploy(&basic).unwrap();
    assert!(world.plan(&basic).unwrap().is_noop());
}

#[test]
fn a_changed_prop_updates_in_place() {
    let world = World::new();
    let app = |size: u32| {
        document_with(
            json!([widget("Main", json!({ "size": size }))]),
            json!({ "name": reference("Main", "name") }),
        )
    };
    let before = output_text(&world.deploy(&app(1)).unwrap(), "name");

    let plan = world.plan(&app(5)).unwrap();
    let change = plan.change("Main").unwrap();
    assert_eq!(change.action, Action::Update);
    assert!(!change.conditional);
    assert_eq!(change.props.len(), 1);
    assert_eq!(change.props[0].path, "size");
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 1 to update\n\n~ Main (Test.Widget)\n    target {before:?}\n    ~ size: 1 → 5\n"
        )
    );

    let after = output_text(&world.deploy(&app(5)).unwrap(), "name");
    assert_eq!(before, after, "an update keeps the physical name");
    assert_eq!(world.cloud.get(&after).unwrap().size, 5);
    assert_eq!(world.cloud.log(), ["create Main", "update Main"]);
}

fn base_and_user(region: &str) -> Value {
    document_with(
        json!([
            widget("Base", json!({ "region": region })),
            widget("User", json!({ "label": reference("Base", "name") })),
        ]),
        json!({ "base": reference("Base", "name"), "user": reference("User", "name") }),
    )
}

#[test]
fn a_replacement_moves_dependents_before_the_old_one_is_deleted() {
    let world = World::new();
    let old_base = output_text(&world.deploy(&base_and_user("eu")).unwrap(), "base");
    world.cloud.clear_log();

    let shown = Mutex::new(Vec::new());
    let seen = Meanwhile(
        |plan: &Plan| *shown.lock().unwrap() = plan.changes.clone(),
        false,
    );
    let second = world.deploy_with(&base_and_user("us"), &seen).unwrap();
    let shown = shown.into_inner().unwrap();
    assert_eq!(shown[0].action, Action::Replace);
    let user = &shown[1];
    assert_eq!((user.action, user.conditional), (Action::Update, false));
    assert_eq!(user.props[0].before, Some(json!(old_base)));
    let planned_name = user.props[0].after.clone().unwrap();
    let new_base = output_text(&second, "base");
    assert_ne!(old_base, new_base, "a replacement gets a new physical name");
    assert_eq!(
        json!(new_base),
        planned_name,
        "the plan named the new widget"
    );
    assert_eq!(
        world.cloud.log(),
        ["create Base", "update User", "delete Base"]
    );
    assert!(world.cloud.get(&old_base).is_none());
    assert_eq!(world.cloud.get(&new_base).unwrap().region, "us");
    assert_eq!(
        world
            .cloud
            .get(&output_text(&second, "user"))
            .unwrap()
            .label,
        new_base
    );
    assert!(
        world
            .rows("unit")
            .iter()
            .all(|row| row.retired().is_empty() && row.status() == Status::Live)
    );
}

#[test]
fn what_is_not_known_yet_is_shown_as_such_and_the_deploy_stays_within_the_plan() {
    let world = World::new();
    world.cloud.state().foresees_nothing = true;
    world.deploy(&base_and_user("eu")).unwrap();

    let plan = world.plan(&base_and_user("us")).unwrap();
    let user = plan.change("User").unwrap();
    assert_eq!((user.action, user.conditional), (Action::Update, true));
    assert_eq!(
        plan.to_string().lines().skip(2).collect::<Vec<_>>(),
        [
            "± Base (Test.Widget)",
            &format!(
                "    target {:?}",
                plan.change("Base").unwrap().target.as_ref().unwrap()
            ),
            "    ~ region: \"eu\" → \"us\"",
            &format!(
                "    delete after deployment {}",
                user.props[0].before.as_ref().unwrap()
            ),
            "    provider permissions unreported",
            "~ User (Test.Widget) if what it depends on changes",
            &format!(
                "    ~ label: {} → <known after deploy>",
                user.props[0].before.as_ref().unwrap()
            ),
            "    permissions depend on unresolved inputs",
        ]
    );
    assert!(
        plan.to_string()
            .starts_with("Plan: 1 to replace, 1 may update\n")
    );

    let deployment = world
        .deploy_with(&base_and_user("us"), &ApprovePlanned)
        .unwrap();
    assert_eq!(deployment.action("User"), Some(Action::Update));
}

#[test]
fn a_deploy_stops_and_asks_when_a_known_value_turns_out_different() {
    let world = World::new();
    world.cloud.state().forecasts_stale = true;
    let app = |size: u32, color: &str| {
        document(json!([
            widget("Base", json!({ "size": size })),
            widget(
                "User",
                json!({ "name": "user", "label": color, "size": reference("Base", "size") })
            ),
        ]))
    };
    world.deploy(&app(1, "red")).unwrap();

    let plan = world.plan(&app(2, "blue")).unwrap();
    let user = plan.change("User").unwrap();
    assert_eq!((user.action, user.conditional), (Action::Update, false));
    let error = world
        .deploy_with(&app(2, "blue"), &ApprovePlanned)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "User: stopped before changing it: its actual inputs differ from the approved inputs. Deploy again to see the new plan"
    );
    assert_eq!(world.cloud.get("user").unwrap().label, "red");

    world.deploy_with(&app(2, "blue"), &ApproveAll).unwrap();
    let user = world.cloud.get("user").unwrap();
    assert_eq!((user.label.as_str(), user.size), ("blue", 2));
}

#[test]
fn a_no_op_records_where_its_inputs_now_come_from() {
    let world = World::new();
    let app = |label: Value| {
        document(json!([
            widget("Base", json!({"name": "base"})),
            widget("User", json!({"name": "user", "label": label})),
        ]))
    };
    world.deploy(&app(reference("Base", "name"))).unwrap();
    let before = world.row("User").unwrap();
    let computed = app(json!({"$concat": [reference("Base", "name")]}));
    let deployed = world.deploy(&computed).unwrap();
    assert_eq!(deployed.action("User"), Some(Action::Noop));
    assert_ne!(world.row("User").unwrap().links(), before.links());
}

#[test]
fn a_no_op_records_the_destination_its_provider_reports_now() {
    let world = World::new();
    let app = document(json!([widget("Main", json!({"name": "main"}))]));
    world.deploy(&app).unwrap();
    assert_eq!(world.row("Main").unwrap().current().destination(), None);
    world.cloud.state().destination = Some("here".into());
    assert_eq!(
        world.deploy(&app).unwrap().action("Main"),
        Some(Action::Noop)
    );
    let main = world.row("Main").unwrap();
    assert_eq!(main.current().destination(), Some("here"));
}

#[test]
fn a_conditional_update_does_nothing_when_the_value_turns_out_unchanged() {
    let world = World::new();
    world.cloud.state().foresees_nothing = true;
    let app = |size: u32| {
        document(json!([
            widget("Base", json!({ "size": size })),
            widget("User", json!({ "label": reference("Base", "name") })),
        ]))
    };
    world.deploy(&app(1)).unwrap();
    world.cloud.clear_log();

    let plan = world.plan(&app(2)).unwrap();
    let user = plan.change("User").unwrap();
    assert_eq!((user.action, user.conditional), (Action::Update, true));

    let deployment = world.deploy_with(&app(2), &ApprovePlanned).unwrap();
    assert_eq!(deployment.action("User"), Some(Action::Noop));
    assert_eq!(world.cloud.log(), ["update Base"]);
}

#[test]
fn a_deploy_stops_and_asks_before_doing_more_than_the_plan_showed() {
    let world = World::new();
    world.cloud.state().foresees_nothing = true;
    let app = |region: &str| {
        document(json!([
            widget("Base", json!({ "region": region })),
            widget("User", json!({ "region": reference("Base", "name") })),
        ]))
    };
    world.deploy(&app("eu")).unwrap();

    let plan = world.plan(&app("us")).unwrap();
    let user = plan.change("User").unwrap();
    assert_eq!((user.action, user.conditional), (Action::Update, true));

    let error = world
        .deploy_with(&app("us"), &ApprovePlanned)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "User: stopped before changing it: it needs a replacement, and the plan showed an update. Deploy again to see the new plan"
    );
    assert_eq!(world.row("User").unwrap().status(), Status::Live);
    assert_eq!(world.cloud.names().len(), 3, "the old Base is still there");

    let plan = world.plan(&app("us")).unwrap();
    let user = plan.change("User").unwrap();
    assert_eq!((user.action, user.conditional), (Action::Replace, false));
    let base = plan.change("Base").unwrap();
    assert_eq!((base.action, base.leftovers), (Action::Noop, 1));
    assert!(!plan.is_noop());
    let text = plan.to_string();
    let under = &text[text.find("• Base").unwrap_or_else(|| panic!("{text}"))..];
    assert!(under.contains("    delete after deployment \""), "{text}");
    assert!(!text.contains("replaced instance(s)"), "{text}");
    let deployment = world.deploy_with(&app("us"), &ApprovePlanned).unwrap();
    assert_eq!(deployment.action("User"), Some(Action::Replace));
    assert_eq!(world.cloud.names().len(), 2);
    assert!(world.plan(&app("us")).unwrap().is_noop());
}

#[test]
fn an_approver_that_agrees_lets_the_deploy_go_on() {
    let world = World::new();
    world.cloud.state().foresees_nothing = true;
    let app = |region: &str| {
        document(json!([
            widget("Base", json!({ "region": region })),
            widget("User", json!({ "region": reference("Base", "name") })),
        ]))
    };
    world.deploy(&app("eu")).unwrap();
    let deployment = world.deploy_with(&app("us"), &ApproveAll).unwrap();
    assert_eq!(deployment.action("User"), Some(Action::Replace));
    assert_eq!(world.cloud.names().len(), 2);
}

#[test]
fn resources_removed_from_the_document_are_deleted_dependents_first() {
    let world = World::new();
    let full = document(json!([
        widget("Stays", json!({})),
        widget("Base", json!({})),
        widget("Middle", json!({ "label": reference("Base", "name") })),
        widget("Top", json!({ "label": reference("Middle", "name") })),
    ]));
    world.deploy(&full).unwrap();
    assert_eq!(world.cloud.names().len(), 4);
    world.cloud.clear_log();

    let less = document(json!([widget("Stays", json!({}))]));
    let plan = world.plan(&less).unwrap();
    assert_eq!(plan.count(Action::Delete), 3);
    assert_eq!(plan.change("Stays").unwrap().action, Action::Noop);

    world.deploy(&less).unwrap();
    assert_eq!(
        world.cloud.log(),
        ["delete Top", "delete Middle", "delete Base"]
    );
    assert_eq!(world.cloud.names().len(), 1);
}

#[test]
fn destroy_deletes_everything_and_clears_state() {
    let world = World::new();
    let app = document_with(
        json!([
            widget("Base", json!({})),
            widget("User", json!({ "label": reference("Base", "name") })),
        ]),
        json!({ "base": reference("Base", "name") }),
    );
    world.deploy(&app).unwrap();
    assert!(
        block_on(world.state.outputs("test", "unit"))
            .unwrap()
            .is_some()
    );
    world.cloud.clear_log();

    let empty = Document::empty("test", "unit");
    let plan = block_on(world.engine().plan(&empty)).unwrap();
    assert_eq!(plan.count(Action::Delete), 2);
    world.destroy("unit").unwrap();

    assert_eq!(world.cloud.log(), ["delete User", "delete Base"]);
    assert!(world.cloud.names().is_empty());
    assert!(world.rows("unit").is_empty());
    assert!(
        block_on(world.state.outputs("test", "unit"))
            .unwrap()
            .is_none()
    );
    assert!(block_on(world.state.stages("test")).unwrap().is_empty());
}

#[test]
fn stages_are_isolated() {
    let world = World::new();
    let app = |stage: &str| {
        stage_document(
            stage,
            json!([widget("Main", json!({ "label": stage }))]),
            json!({ "name": reference("Main", "name") }),
        )
    };
    let dev = output_text(&world.deploy(&app("dev")).unwrap(), "name");
    let prod = output_text(&world.deploy(&app("prod")).unwrap(), "name");
    assert_ne!(dev, prod);
    assert_eq!(world.cloud.get(&prod).unwrap().label, "prod");

    world.destroy("dev").unwrap();
    assert!(world.cloud.get(&dev).is_none());
    assert!(
        world.cloud.get(&prod).is_some(),
        "destroying dev must not touch prod"
    );
    assert_eq!(block_on(world.state.stages("test")).unwrap(), ["prod"]);
}

#[test]
fn a_failure_skips_dependents_keeps_the_rest_and_the_next_deploy_resumes() {
    let world = World::new();
    let app = document(json!([
        widget("Broken", json!({})),
        widget("Dependent", json!({ "label": reference("Broken", "name") })),
        widget("Independent", json!({})),
    ]));
    world.cloud.fail(&["Broken"]);

    let error = world.deploy(&app).unwrap_err().to_string();
    assert_eq!(error, "Broken: the pretend cloud refused Broken");
    assert_eq!(world.cloud.log(), ["create Independent"]);
    assert!(
        world
            .events()
            .contains(&"skipped Dependent because of Broken".to_string())
    );

    let broken = world.row("Broken").unwrap();
    assert_eq!(broken.status(), Status::Pending(Step::Create));
    assert!(world.row("Dependent").is_none());
    let instance = broken.current().instance().to_owned();

    world.cloud.fail(&[]);
    world.cloud.clear_log();
    let plan = world.plan(&app).unwrap();
    assert_eq!(plan.change("Broken").unwrap().action, Action::Create);
    assert_eq!(plan.change("Independent").unwrap().action, Action::Noop);

    world.deploy(&app).unwrap();
    assert_eq!(world.cloud.log(), ["create Broken", "create Dependent"]);
    let broken = world.row("Broken").unwrap();
    assert_eq!(broken.status(), Status::Live);
    assert_eq!(
        broken.current().instance(),
        instance,
        "the retry reuses the instance, so the name is the same"
    );
}

#[test]
fn a_failed_deploy_does_not_delete_what_is_no_longer_declared() {
    let world = World::new();
    world
        .deploy(&document(json!([widget("Old", json!({}))])))
        .unwrap();

    let next = document(json!([widget("New", json!({}))]));
    world.cloud.fail(&["New"]);
    let error = world.deploy(&next).unwrap_err().to_string();
    assert!(error.contains("left in place"), "{error}");
    assert_eq!(
        world.cloud.names().len(),
        1,
        "Old must survive a failed deploy"
    );

    world.cloud.fail(&[]);
    world.deploy(&next).unwrap();
    assert_eq!(world.cloud.names().len(), 1);
    assert!(world.cloud.names()[0].contains("-New-"));
}

#[test]
fn an_interrupted_update_runs_again_even_if_the_props_now_match_state() {
    let world = World::new();
    let app = |size: u32| document(json!([widget("Main", json!({ "size": size }))]));
    world.deploy(&app(1)).unwrap();

    world.cloud.fail(&["Main"]);
    world.deploy(&app(2)).unwrap_err();
    let row = world.row("Main").unwrap();
    assert_eq!(row.status(), Status::Pending(Step::Update));
    assert_eq!(
        serde_json::to_value(&row.current().inputs().props).unwrap()["size"],
        1,
        "state keeps the last good props during an update"
    );

    world.cloud.fail(&[]);
    world.cloud.clear_log();
    assert_eq!(
        world.plan(&app(1)).unwrap().change("Main").unwrap().action,
        Action::Update
    );
    world.deploy(&app(1)).unwrap();
    assert_eq!(world.cloud.log(), ["observe Main"]);
    assert_eq!(world.row("Main").unwrap().status(), Status::Live);
}

#[test]
fn a_plan_prints_what_a_provider_says_about_a_change() {
    let world = World::new();
    let site = |size: u64| {
        document(json!([widget(
            "Site",
            json!({"size": size, "note": "its public address changes"})
        )]))
    };
    world.deploy(&site(1)).unwrap();

    let plan = world.plan(&site(2)).unwrap();
    let change = plan.change("Site").unwrap();
    assert_eq!(change.action, Action::Update);
    assert_eq!(
        change.lines,
        [Line::Note("its public address changes".into())]
    );
    let text = plan.to_string();
    assert!(
        text.lines()
            .any(|line| line == "    its public address changes"),
        "{text}"
    );

    let plan = world.plan(&site(1)).unwrap();
    assert!(!plan.to_string().contains("public address"), "{plan}");
}

#[test]
fn a_plan_says_what_goes_with_an_object_it_deletes_or_replaces() {
    let world = World::new();
    let archive = |region: &str| {
        document(json!([widget(
            "Archive",
            json!({"region": region, "holds": "every record in it"})
        )]))
    };
    world.deploy(&archive("eu")).unwrap();
    let loss = "    this also deletes every record in it";

    let plan = world.plan(&archive("us")).unwrap();
    let text = plan.to_string();
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.starts_with("    delete after deployment"))
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(
        lines[at + 1],
        format!("{loss}; none of it is copied to the replacement"),
        "{text}"
    );
    let change = plan.change("Archive").unwrap();
    assert_eq!(
        change.lines,
        [Line::Goes {
            generation: change.removals[0].instance.clone(),
            what: Gone::Loses("every record in it".into()),
        }]
    );
    let json = serde_json::to_value(change).unwrap();
    assert_eq!(
        json["lines"],
        json!([{"goes": {
            "generation": change.removals[0].instance,
            "loses": "every record in it",
        }}])
    );
    let read: spelter_engine::Change = serde_json::from_value(json).unwrap();
    assert_eq!(&read, change);

    let plan = world.plan(&document(json!([]))).unwrap();
    let text = plan.to_string();
    assert!(text.contains("- Archive (Test.Widget)"), "{text}");
    assert_eq!(
        text.lines().filter(|line| *line == loss).count(),
        1,
        "{text}"
    );

    let mut kept = archive("eu");
    kept["resources"][0]["retain"] = json!(true);
    world.deploy(&kept).unwrap();
    let plan = world.plan(&document(json!([]))).unwrap();
    assert!(!plan.to_string().contains("this also deletes"), "{plan}");
    assert!(plan.change("Archive").unwrap().lines.is_empty());

    let world = World::new();
    world
        .deploy(&document(json!([widget("Plain", json!({}))])))
        .unwrap();
    let plan = world.plan(&document(json!([]))).unwrap();
    assert!(!plan.to_string().contains("this also deletes"), "{plan}");
}

#[test]
fn retained_resources_are_forgotten_but_stay_in_the_cloud() {
    let world = World::new();
    let mut precious = widget("Precious", json!({}));
    precious["retain"] = json!(true);
    world.deploy(&document(json!([precious]))).unwrap();
    world.cloud.clear_log();

    let empty = document(json!([]));
    let plan = world.plan(&empty).unwrap();
    assert_eq!(plan.change("Precious").unwrap().action, Action::Forget);
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 1 to forget\n\n- Precious (Test.Widget) retained\n    target {:?}\n",
            world.cloud.names()[0]
        )
    );
    let deployment = world.deploy(&empty).unwrap();

    assert_eq!(deployment.action("Precious"), Some(Action::Forget));
    assert!(world.cloud.log().is_empty());
    assert_eq!(world.cloud.names().len(), 1);
    assert!(world.rows("unit").is_empty());
}

#[test]
fn something_that_exists_already_is_refused_while_planning_unless_adopted() {
    let mut world = World::new();
    world.cloud.insert_foreign("legacy-widget");
    let app = document(json!([widget(
        "Legacy",
        json!({ "name": "legacy-widget", "size": 9 })
    )]));

    let error = world.plan(&app).unwrap_err().to_string();
    assert_eq!(
        error,
        "Legacy: it already exists and has no ownership record in this state; deploy allowing adoption to take it over"
    );
    assert!(world.deploy(&app).is_err());
    assert_eq!(world.cloud.get("legacy-widget").unwrap().size, 1);
    assert!(world.rows("unit").is_empty());

    world.options.adopt = true;
    let plan = world.plan(&app).unwrap();
    assert_eq!(
        plan.to_string(),
        "Plan: 1 to adopt\n\n+ Legacy (Test.Widget) exists already\n    target \"legacy-widget\"\n    + name: \"legacy-widget\"\n    + size: 9\n    provider permissions unreported\n"
    );
    let deployment = world.deploy(&app).unwrap();
    assert_eq!(deployment.action("Legacy"), Some(Action::Adopt));
    let adopted = world.cloud.get("legacy-widget").unwrap();
    assert_eq!(adopted.size, 9);
    assert_eq!(adopted.owner.as_deref(), Some("test"));
}

#[test]
fn text_that_reads_like_a_secret_is_never_taken_for_one() {
    let world = World::keyed();
    world.secret("A", "canary");
    world.secret("B", "canary");
    world.secret("X>foo", "canary");
    let shown = |text: Value| {
        let plan = world
            .plan(&function(json!({ "token": {
                "capability": "Test.Token",
                "on": [],
                "allow": [{ "text": text }],
                "wiring": "TOKEN",
            } })))
            .unwrap();
        let change = plan.change("Api").unwrap();
        let after = change.access.as_ref().unwrap().after.as_ref().unwrap();
        (
            after.bindings["token"][0]["text"].clone(),
            change.grants[0].allow[0]["text"].clone(),
            plan.to_string(),
        )
    };
    let (statement, grant, _) = shown(json!({ "$secret": "A" }));
    assert_eq!(statement, json!("<secret A>"));
    assert_eq!(grant, json!("<secret A>"));
    for text in [
        "<secret A>",
        "<secret>",
        "<known after deploy>",
        "Bearer <secret A>",
    ] {
        let marked = format!("<text {text}>");
        let (statement, grant, plan) = shown(json!(text));
        assert_eq!(statement, json!(marked));
        assert_eq!(grant, json!(marked));
        assert!(plan.contains(&marked), "{plan}");
    }
    let secret = json!({ "$secret": "A" });
    let joined = |parts: Value| shown(json!({ "$concat": parts })).1;
    assert_eq!(joined(json!(["Bearer ", secret])), "Bearer <secret A>");
    assert_eq!(
        joined(json!(["<secret B>", secret])),
        "<<secret B><secret A>"
    );
    assert_eq!(
        joined(json!([{ "$secret": "B" }, secret])),
        "<secret B><secret A>"
    );
    assert_eq!(
        joined(json!(["<Notes.arn>", secret])),
        "<<Notes.arn><secret A>"
    );
    assert_eq!(
        joined(json!([reference("Notes", "arn"), secret])),
        "<Notes.arn><secret A>"
    );
    assert_eq!(shown(json!({ "$secret": "X>foo" })).0, "<secret \"X>foo\">");
}

#[test]
fn a_recorded_object_that_is_gone_is_made_again_only_over_nothing_or_with_adopt() {
    let mut world = World::new();
    let app = |size: u64| document(json!([widget("Main", json!({ "size": size }))]));
    world.deploy(&app(3)).unwrap();
    let name = world.cloud.names()[0].clone();
    world.cloud.replace_by_hand(&name);
    world.cloud.clear_log();

    for attempt in [
        world.plan(&app(4)).map(|_| ()),
        world.deploy(&app(4)).map(|_| ()),
    ] {
        assert_eq!(
            attempt.unwrap_err().to_string(),
            "Main: its recorded object is gone and another is in its place: it already exists and has no ownership record in this state; deploy allowing adoption to take it over"
        );
    }
    assert_eq!(world.cloud.get(&name).unwrap().owner, None);
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());

    world.options.adopt = true;
    let plan = world.plan(&app(4)).unwrap();
    let change = plan.change("Main").unwrap();
    assert_eq!(change.action, Action::Create);
    assert!(change.adopting);
    assert!(
        plan.to_string()
            .contains("Main (Test.Widget) adopting an existing target"),
        "{plan}"
    );
    assert_eq!(world.cloud.state().planned_adopting, ["Main"]);
    world.deploy(&app(4)).unwrap();
    let taken = world.cloud.get(&name).unwrap();
    assert_eq!(taken.owner.as_deref(), Some("test"));
    assert_eq!(taken.size, 4);
    world.options.adopt = false;
    assert!(world.plan(&app(4)).unwrap().is_noop());
}

#[test]
fn a_repair_takes_over_nothing_and_says_so() {
    for adopt in [false, true] {
        let mut world = World::new();
        let app = document(json!([widget("Main", json!({ "size": 3 }))]));
        world.deploy(&app).unwrap();
        let name = world.cloud.names()[0].clone();
        world.cloud.replace_by_hand(&name);
        world.cloud.clear_log();
        world.options.adopt = adopt;

        let error = block_on(world.engine().repair(
            "test",
            "unit",
            &spelter_engine::ApprovePlanned,
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("its recorded object is gone and another is in its place")
                && error.contains("deploy allowing adoption to take it over")
                && !error.contains("adoption is disabled on this resource"),
            "{error}"
        );
        assert!(
            error.contains("it already exists and has no ownership record in this state"),
            "{error}"
        );
        assert_eq!(world.cloud.get(&name).unwrap().owner, None);
        assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
    }

    let mut world = World::new();
    let app = document(json!([widget("Main", json!({ "size": 3 }))]));
    world.deploy(&app).unwrap();
    let name = world.cloud.names()[0].clone();
    world.cloud.replace_by_hand(&name);
    {
        let mut cloud = world.cloud.state();
        let widget = cloud.widgets.get_mut(&name).unwrap();
        widget.owner = Some("test (released)".to_owned());
        widget.writer = Some("let-go".to_owned());
    }
    world.options.adopt = true;
    let error = block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains(
            "it already exists: it was kept by an earlier deploy or destroy of this stack and stage; deploy allowing adoption to take it back"
        ),
        "{error}"
    );
}

#[test]
fn a_repair_refuses_a_replaced_object_before_it_repairs_anything() {
    for adopt in [false, true] {
        let mut world = World::new();
        let app = document(json!([
            widget("Drifted", json!({ "name": "drifted", "size": 3 })),
            widget("Gone", json!({ "name": "gone", "size": 3 })),
        ]));
        world.deploy(&app).unwrap();
        world.cloud.state().widgets.get_mut("drifted").unwrap().size = 9;
        world.cloud.replace_by_hand("gone");
        world.cloud.clear_log();
        world.options.adopt = adopt;
        let error = block_on(world.engine().repair(
            "test",
            "unit",
            &spelter_engine::ApprovePlanned,
        ))
        .unwrap_err()
        .to_string();
        assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
        assert_eq!(world.cloud.get("drifted").unwrap().size, 9);
        assert_eq!(
            error,
            "Gone: its recorded object is gone and another is in its place: it already exists and has no ownership record in this state; deploy allowing adoption to take it over"
        );
    }
}

#[test]
fn an_object_this_stack_kept_is_taken_back_only_with_adopt_and_the_refusal_says_why() {
    let mut world = World::new();
    world.cloud.insert_released("kept-widget", "test");
    let declared = |adopt: Option<bool>| {
        let mut kept = widget("Kept", json!({ "name": "kept-widget", "size": 9 }));
        if let Some(adopt) = adopt {
            kept["adopt"] = json!(adopt);
        }
        document(json!([kept]))
    };
    for adopt in [None, Some(false)] {
        let error = world.plan(&declared(adopt)).unwrap_err().to_string();
        assert_eq!(
            error,
            "Kept: it already exists: it was kept by an earlier deploy or destroy of this stack and stage; deploy allowing adoption to take it back"
        );
    }
    world.options.adopt = true;
    for adopt in [None, Some(false)] {
        let plan = world.plan(&declared(adopt)).unwrap();
        assert_eq!(plan.change("Kept").unwrap().action, Action::Adopt);
    }
    world.deploy(&declared(Some(false))).unwrap();
    assert_eq!(world.cloud.get("kept-widget").unwrap().size, 9);

    let mut world = World::new();
    world.options.adopt = true;
    world.cloud.insert_released("kept-widget", "another");
    let error = world.plan(&declared(Some(false))).unwrap_err().to_string();
    assert_eq!(
        error,
        "Kept: it already exists and adoption is disabled on this resource"
    );
}

#[test]
fn who_holds_an_object_decides_what_a_plan_may_do_with_it() {
    let mut world = World::new();
    let fixed = |id: &str| widget(id, json!({ "name": "fixed", "size": 2 }));
    world.deploy(&document(json!([fixed("Data")]))).unwrap();
    let cloud = world.cloud.names();
    let rows = world.rows("unit");
    for adopt in [false, true] {
        world.options.adopt = adopt;

        let error = world
            .plan(&document(json!([fixed("Moved")])))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "Moved: it is held by Data, another resource of this stack and stage, and one object cannot belong to two. If Moved is Data under a new ID, declare Moved as renamed from Data"
        );

        let error = world
            .plan(&document(json!([fixed("Data"), fixed("Copy")])))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "Copy: it is held by Data, which the program declares too: Data and Copy claim the same physical object"
        );
    }
    assert_eq!(world.cloud.names(), cloud);
    assert_eq!(world.rows("unit"), rows);

    world.cloud.insert_held("theirs", "other", "their-instance");
    let theirs = document(json!([widget("Theirs", json!({ "name": "theirs" }))]));
    for adopt in [false, true] {
        world.options.adopt = adopt;
        let error = world.plan(&theirs).unwrap_err().to_string();
        assert_eq!(
            error,
            "Theirs: it already exists and is held by stack other, and Spelter takes nothing from that holder, even when asked to adopt"
        );
        assert!(world.deploy(&theirs).is_err());
    }
    assert_eq!(world.cloud.get("theirs").unwrap().label, "made by hand");

    let mut moved = fixed("Moved");
    moved["renamedFrom"] = json!(["Data"]);
    world.options.adopt = false;
    world.cloud.clear_log();
    world.deploy(&document(json!([moved]))).unwrap();
    assert_eq!(world.cloud.log(), ["observe Moved"]);
    assert_eq!(world.cloud.get("fixed").unwrap().size, 2);
}

#[test]
fn a_refusal_says_what_to_write_in_the_words_it_is_given() {
    let mut world = World::new();
    let fixed = |id: &str| widget(id, json!({ "name": "fixed" }));
    world.deploy(&document(json!([fixed("Data")]))).unwrap();
    world.options.advise = |advice| format!("in another language: {advice:?}");
    let error = world
        .plan(&document(json!([fixed("Moved")])))
        .unwrap_err()
        .to_string();
    assert!(
        error.ends_with(
            "one object cannot belong to two. in another language: Rename { id: \"Moved\", old: \"Data\" }"
        ),
        "{error}"
    );
}

#[test]
fn opting_out_of_keeping_an_object_says_what_its_removal_then_deletes() {
    let world = World::new();
    let archive = |retain: bool| {
        let mut archive = widget("Archive", json!({"holds": "every record in it"}));
        archive["retain"] = json!(retain);
        document(json!([archive]))
    };
    world.deploy(&archive(true)).unwrap();
    let plan = world.plan(&archive(false)).unwrap();
    let text = plan.to_string();
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|line| *line == "    deleted on removal")
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        lines[at..].contains(&"    removing it then also deletes every record in it"),
        "{text}"
    );
    world.deploy(&archive(false)).unwrap();
    let text = world.plan(&archive(true)).unwrap().to_string();
    assert!(
        text.contains("retained on removal") && !text.contains("deletes"),
        "{text}"
    );
}

#[test]
fn a_plan_says_in_words_that_content_a_provider_names_changed() {
    let world = World::new();
    let site = |code: &str, size: u64| {
        document(json!([widget("Site", json!({"code": code, "size": size}))]))
    };
    world.deploy(&site("aaa", 1)).unwrap();
    let text = world.plan(&site("bbb", 1)).unwrap().to_string();
    let lines: Vec<&str> = text.lines().collect();
    let heading = lines.iter().position(|l| l.starts_with("~ Site")).unwrap();
    assert!(lines[heading..].contains(&"    code changed"), "{text}");
    let text = world.plan(&site("aaa", 2)).unwrap().to_string();
    assert!(!text.contains("changed"), "{text}");
}

#[test]
fn a_resource_whose_state_was_lost_is_found_again_not_duplicated() {
    let world = World::new();
    let app = document(json!([widget("Named", json!({ "name": "fixed-name" }))]));
    world.deploy(&app).unwrap();

    let again = World::on(world.cloud.clone(), MemoryState::new());
    world.cloud.clear_log();
    let deployment = again.deploy(&app).unwrap();
    assert_eq!(deployment.action("Named"), Some(Action::Create));
    assert_eq!(world.cloud.log(), ["observe Named"]);
    assert_eq!(world.cloud.names(), ["fixed-name"]);
}

fn everything_recorded(world: &World) -> String {
    let outputs = block_on(world.state.outputs("test", "unit")).unwrap();
    format!(
        "{} {}",
        serde_json::to_string(&world.rows("unit")).unwrap(),
        serde_json::to_string(&outputs).unwrap()
    )
}

#[test]
fn a_secret_reaches_the_provider_but_never_the_plan_or_the_state() {
    let world = World::keyed();
    world.secret("TOKEN", "first-token");
    let app = document_with(
        json!([widget("Main", json!({ "token": { "$secret": "TOKEN" } }))]),
        json!({ "name": reference("Main", "name"), "token": { "$secret": "TOKEN" } }),
    );
    let deployment = world.deploy(&app).unwrap();
    let name = output_text(&deployment, "name");
    assert_eq!(
        world.cloud.get(&name).unwrap().token.as_deref(),
        Some("first-token"),
        "the provider gets the value"
    );
    assert!(!format!("{deployment:?}").contains("first-token"));
    assert_eq!(deployment.outputs.redacted()["token"], "<secret>");
    let recorded = everything_recorded(&world);
    assert!(
        !recorded.contains("first-token"),
        "state holds a secret: {recorded}"
    );
    assert!(recorded.contains("$sealed"), "{recorded}");

    world.cloud.clear_log();
    assert!(world.plan(&app).unwrap().is_noop());
    world.deploy(&app).unwrap();
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());

    world.secret("TOKEN", "second-token");
    let plan = world.plan(&app).unwrap();
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 1 to update\n\n~ Main (Test.Widget)\n    target {name:?}\n    ~ token: <secret> → <secret>\n"
        )
    );
    assert!(!format!("{plan:?}").contains("second-token"));
    world.deploy(&app).unwrap();
    assert_eq!(world.cloud.log(), ["rotate Main", "update Main"]);
    assert_eq!(
        world.cloud.get(&name).unwrap().token.as_deref(),
        Some("second-token")
    );
    let recorded = everything_recorded(&world);
    assert!(
        !recorded.contains("first-token") && !recorded.contains("second-token"),
        "state holds a secret: {recorded}"
    );
}

#[test]
fn every_missing_secret_is_reported_before_anything_is_changed() {
    let world = World::keyed();
    let app = document(json!([
        widget("Fine", json!({})),
        widget("One", json!({ "token": { "$secret": "FIRST" } })),
        widget("Two", json!({ "token": { "$secret": "SECOND" } })),
    ]));
    let error = world.deploy(&app).unwrap_err().to_string();
    assert_eq!(
        error,
        "could not read secret FIRST\ncould not read secret SECOND"
    );
    assert!(world.cloud.names().is_empty());
    assert!(world.rows("unit").is_empty());
}

#[test]
fn a_resource_in_state_whose_provider_is_gone_is_reported_not_ignored() {
    let world = World::new();
    world
        .deploy(&document(json!([widget("Main", json!({}))])))
        .unwrap();

    let mut without = World::on(world.cloud.clone(), world.state.clone());
    without.providers = spelter_engine::Providers::new();
    let error = without
        .deploy(&document(json!([])))
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "state holds Main, a Test.Widget, and this program no longer has a provider for that type; give the program the provider from test-cloud again to change or delete it"
    );
    assert_eq!(world.cloud.names().len(), 1, "nothing was deleted");
}

#[test]
fn the_plan_reads_like_the_documentation() {
    let world = World::new();
    let app = document(json!([widget("Main", json!({ "size": 3 }))]));
    let plan = world.plan(&app).unwrap();
    let target = plan.change("Main").unwrap().target.as_ref().unwrap();
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 1 to create\n\n+ Main (Test.Widget)\n    target {target:?}\n    + size: 3\n    provider permissions unreported\n"
        )
    );
    world.deploy(&app).unwrap();
    assert_eq!(
        world.plan(&app).unwrap().to_string(),
        "Plan: no changes\n\n• Main (Test.Widget)\n"
    );
}

fn function(given: Value) -> Value {
    document_with(
        json!([
            widget("Notes", json!({})),
            { "id": "Api", "type": "Test.Func", "props": {}, "given": given },
        ]),
        json!({ "given": reference("Api", "given") }),
    )
}

fn capability(may: &str, action: &str) -> Value {
    json!({
        "capability": format!("Test.{action}"),
        "may": may,
        "on": ["Notes"],
        "allow": [{ "actions": [action], "resources": [reference("Notes", "arn")] }],
        "wiring": reference("Notes", "name"),
    })
}

#[test]
fn a_secret_stays_in_a_plan_whose_other_inputs_are_not_known_yet() {
    let world = World::keyed();
    world.secret("OLD", "hunter2");
    world.secret("NEW", "hunter3");
    let stack = |region: &str, secret: &str| {
        let base = widget("Base", json!({"region": region}));
        let props = json!({"label": reference("Base", "name"), "token": {"$secret": secret}});
        document(json!([base, widget("Api", props)]))
    };
    let text = |stack: Value| world.plan(&stack).unwrap().to_string();
    let line = |mark: char, name: &str| format!("    {mark} secret \"{name}\" → /props/token\n");
    world.deploy(&stack("eu", "OLD")).unwrap();
    world.cloud.state().foresees_nothing = true;

    let moved = text(stack("us", "OLD"));
    assert!(
        moved.contains("permissions depend on unresolved inputs"),
        "{moved}"
    );
    assert!(!moved.contains("secret \"OLD\""), "{moved}");

    let turned = text(stack("us", "NEW"));
    assert!(turned.contains(&line('-', "OLD")), "{turned}");
    assert!(turned.contains(&line('+', "NEW")), "{turned}");
}

#[test]
fn the_plan_says_what_a_function_may_do_in_words() {
    let world = World::keyed();
    world.secret("TOKEN", "hunter2");
    let first = function(json!({
        "read": capability("read", "Get"),
        "token": { "capability": "Test.Secret", "wiring": { "$secret": "TOKEN" } },
    }));
    let plan = world.plan(&first).unwrap();
    let target = plan.change("Notes").unwrap().target.as_ref().unwrap();
    let api = plan.change("Api").unwrap().target.as_ref().unwrap();
    let policy = json!([{"actions":["Get"], "resources":[format!("arn:test:widget/{target}")]}]);
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 2 to create\n\n+ Notes (Test.Widget)\n    target {target:?}\n    provider permissions unreported\n+ Api (Test.Func)\n    target {api:?}\n    permissions require review\n    + secret \"TOKEN\" → /given/token/wiring\n    + may read Notes\n      {policy}\n    + is given token (Test.Secret)\n"
        )
    );
    let deployment = world.deploy(&first).unwrap();

    let notes = deployment.resources["Notes"].clone();
    assert_eq!(
        output(&deployment, "given"),
        json!({
            "read": {
                "allow": [{ "actions": ["Get"], "resources": [notes["arn"]] }],
                "wiring": notes["name"],
            },
            "token": { "allow": null, "wiring": "<secret>" },
        })
    );
    assert_eq!(world.row("Api").unwrap().current().upstream(), ["Notes"]);

    let second = function(json!({
        "write": capability("write", "Put"),
        "token": { "capability": "Test.Secret", "wiring": { "$secret": "TOKEN" } },
    }));
    let read = json!([{"actions":["Get"], "resources":[notes["arn"]]}]);
    let write = json!([{"actions":["Put"], "resources":[notes["arn"]]}]);
    let plan = world.plan(&second).unwrap();
    let api = plan.change("Api").unwrap().target.as_ref().unwrap();
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 1 to update\n\n• Notes (Test.Widget)\n~ Api (Test.Func)\n    target {api:?}\n    permissions require review\n    - may no longer read Notes\n      {read}\n    + may write Notes\n      {write}\n"
        )
    );
    world.deploy(&second).unwrap();
    assert!(world.plan(&second).unwrap().is_noop());
}

#[test]
fn a_provider_that_is_not_ready_is_tried_again_until_patience_runs_out() {
    let mut world = World::new();
    let app = document(json!([widget("Main", json!({}))]));
    world.cloud.state().not_ready.insert("Main".to_string(), 3);

    world.deploy(&app).unwrap();
    assert_eq!(
        *world.slept.lock().unwrap(),
        [
            Duration::from_millis(250),
            Duration::from_millis(500),
            Duration::from_secs(1)
        ]
    );
    assert_eq!(
        world.events(),
        [
            "started Main Create",
            "waiting Main: Main is not ready yet",
            "waiting Main: Main is not ready yet",
            "waiting Main: Main is not ready yet",
            "finished Main Create",
        ]
    );

    world.options.patience = Duration::from_millis(600);
    world.slept.lock().unwrap().clear();
    world
        .cloud
        .state()
        .not_ready
        .insert("Other".to_string(), 100);
    let error = world
        .deploy(&document(json!([
            widget("Main", json!({})),
            widget("Other", json!({})),
        ])))
        .unwrap_err();
    assert_eq!(error.to_string(), "Other: Other is not ready yet");
    assert_eq!(world.slept.lock().unwrap().len(), 2);
}

#[test]
fn only_one_deploy_of_a_stage_runs_at_a_time() {
    let world = World::new();
    let app = document(json!([widget("Main", json!({}))]));
    let held = block_on(world.state.lock("test", "unit")).unwrap();
    let error = world.deploy(&app).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Conflict);
    assert_eq!(
        error.to_string(),
        "another deploy of test stage unit is running; wait for it to finish"
    );
    assert!(world.cloud.names().is_empty());
    drop(held);
    world.deploy(&app).unwrap();
}

#[test]
fn provider_calls_are_bounded() {
    let mut world = World::new();
    world.options.concurrency = 3;
    let widgets: Vec<Value> = (0..10)
        .map(|index| widget(&format!("W{index}"), json!({})))
        .collect();
    world.deploy(&document(json!(widgets))).unwrap();
    assert_eq!(world.cloud.names().len(), 10);
    assert_eq!(world.cloud.state().most_in_flight, 3);
}

#[test]
fn a_plan_is_not_applied_to_state_it_was_not_made_for() {
    let world = World::new();
    let first = Document::read(&document(json!([widget("Main", json!({}))]))).unwrap();
    let apply =
        |saved: &SavedPlan| block_on(world.engine().apply_saved(saved, saved.digest(), false));
    let (_, stale) = block_on(world.engine().save(&first)).unwrap();

    world
        .deploy(&document(json!([widget("Other", json!({}))])))
        .unwrap();
    let error = apply(&stale).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Conflict);
    assert_eq!(
        error.to_string(),
        "state changed outside the approved apply at Other. Plan again"
    );
    assert_eq!(world.cloud.names().len(), 1);

    let (_, saved) = block_on(world.engine().save(&first)).unwrap();
    let (deployment, _) = apply(&saved).unwrap();
    assert_eq!(deployment.action("Main"), Some(Action::Create));
    assert_eq!(deployment.action("Other"), Some(Action::Delete));
}

#[test]
fn mistakes_in_a_document_are_reported_while_planning() {
    let world = World::new();
    world
        .deploy(&document(json!([widget("Main", json!({}))])))
        .unwrap();

    let retyped = document(json!([{ "id": "Main", "type": "Test.Func", "props": {} }]));
    assert_eq!(
        world.plan(&retyped).unwrap_err().to_string(),
        "Main: it was deployed as Test.Widget and is now declared as Test.Func; give the new resource a different ID"
    );

    world
        .deploy(&document(json!([
            widget("Main", json!({})),
            widget("Spare", json!({})),
        ])))
        .unwrap();
    let retyped = document(json!([
        { "id": "Main", "type": "Test.Func", "props": {} },
        { "id": "Spare", "type": "Test.Func", "props": {} },
    ]));
    assert_eq!(
        world.plan(&retyped).unwrap_err().to_string(),
        "Main and Spare: it was deployed as Test.Widget and is now declared as Test.Func; give the new resource a different ID"
    );

    let unknown = document(json!([{ "id": "Thing", "type": "Other.Thing", "props": {} }]));
    assert_eq!(
        world.plan(&unknown).unwrap_err().to_string(),
        "Thing: this program has no provider for Other.Thing"
    );

    let unknown = document(json!([
        { "id": "Thing", "type": "Other.Thing", "props": {} },
        { "id": "Other", "type": "Other.Thing", "props": {} },
    ]));
    assert_eq!(
        world.plan(&unknown).unwrap_err().to_string(),
        "Thing and Other: this program has no provider for Other.Thing"
    );

    let local = document(json!([
        { "id": "Main", "type": "Test.Widget", "local": true, "props": {} },
        { "id": "Spare", "type": "Test.Widget", "local": true, "props": {} },
        { "id": "Thing", "type": "Other.Thing", "local": true, "props": {} },
    ]));
    let error = world.plan(&local).unwrap_err().to_string();
    assert!(
        error.starts_with(
            "no local provider for Test.Widget (Main and Spare) and Other.Thing (Thing). "
        ),
        "{error}"
    );
    assert!(error.contains("a local development session"), "{error}");
    assert_eq!(error.lines().count(), 1, "{error}");

    let cycle = document(json!([
        widget("A", json!({ "label": reference("B", "name") })),
        widget("B", json!({ "label": reference("A", "name") })),
    ]));
    assert_eq!(
        world.plan(&cycle).unwrap_err().to_string(),
        "these resources wait for each other, and none can be written first: A needs B.name, B needs A.name. None of them has a name that is known beforehand, so take one of these references out"
    );
}

#[test]
fn local_state_round_trips_through_the_disk() {
    let directory = std::env::temp_dir().join(format!("spelter-state-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let mut world = World::new();
    let app = document(json!([widget("nested/Main", json!({ "size": 4 }))]));
    let on_disk = |world: &World, app: &Value| {
        let store = LocalState::new(&directory);
        let mut engine = world.engine();
        engine.state = &store;
        let document = Document::read(app).unwrap();
        block_on(engine.deploy(&document, &ApproveAll)).unwrap()
    };
    on_disk(&world, &app);

    let path = directory.join("test/unit/resources/nested__Main.json");
    assert!(path.exists(), "expected a state file at {}", path.display());
    let store = LocalState::new(&directory);
    let rows = block_on(store.list("test", "unit")).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id(), "nested/Main");
    assert_eq!(rows[0].origin(), Some("test-cloud"));
    world.cloud.clear_log();
    assert_eq!(
        on_disk(&world, &app).action("nested/Main"),
        Some(Action::Noop)
    );
    assert!(world.cloud.log().is_empty());

    on_disk(&world, &document(json!([])));
    assert!(block_on(store.list("test", "unit")).unwrap().is_empty());
    assert!(!path.exists());
    world.options.adopt = false;
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_cloud_is_shared_between_worlds_but_state_is_not() {
    let cloud = Cloud::default();
    let one = World::on(cloud.clone(), MemoryState::new());
    let two = World::on(cloud.clone(), MemoryState::new());
    one.deploy(&document(json!([widget("Main", json!({}))])))
        .unwrap();
    assert_eq!(cloud.names().len(), 1);
    assert!(two.rows("unit").is_empty());
}

fn named(name: &str) -> Value {
    document(json!([widget("Data", json!({ "name": name }))]))
}

#[test]
fn replacing_a_named_object_requires_adoption_before_either_object_changes() {
    for delete_first in [false, true] {
        let mut world = World::new();
        world.cloud.state().delete_first = delete_first;
        world.deploy(&named("original")).unwrap();
        let before = world.row("Data");
        world.cloud.insert_foreign("target");
        world.cloud.clear_log();

        let error = world.deploy(&named("target")).unwrap_err().to_string();
        assert!(error.contains("allowing adoption"), "{error}");
        assert!(world.cloud.log().is_empty());
        assert_eq!(world.row("Data"), before);
        assert!(world.cloud.get("original").is_some());
        assert_eq!(world.cloud.get("target").unwrap().owner, None);

        world.options.adopt = true;
        world.deploy(&named("target")).unwrap();
        assert_eq!(world.cloud.names(), ["target"]);
        assert_eq!(
            world.cloud.get("target").unwrap().owner.as_deref(),
            Some("test")
        );
    }
}

#[test]
fn reverting_a_failed_replacement_preserves_the_original_object() {
    let world = World::new();
    world.deploy(&named("original")).unwrap();
    let original = world.row("Data").unwrap().current().instance().to_owned();
    world.cloud.fail(&["Data"]);
    assert!(world.deploy(&named("target")).is_err());
    assert_eq!(
        world.row("Data").unwrap().status(),
        Status::Pending(Step::Replace)
    );

    world.cloud.fail(&[]);
    world.deploy(&named("original")).unwrap();
    assert_eq!(world.cloud.names(), ["original"]);
    let row = world.row("Data").unwrap();
    assert_eq!(row.current().instance(), original);
    assert!(row.retired().is_empty());
    assert!(world.plan(&named("original")).unwrap().is_noop());
}

#[test]
fn a_replacement_checks_ownership_after_its_name_resolves() {
    for delete_first in [false, true] {
        let world = World::new();
        world.cloud.state().foresees_nothing = true;
        world.cloud.state().delete_first = delete_first;
        world.deploy(&named("original")).unwrap();
        world.cloud.insert_foreign("target-1");
        let mut app = document(json!([
            widget("Source", json!({ "size": 1 })),
            widget(
                "Data",
                json!({ "name": {"$concat": ["target-", reference("Source", "size")]} })
            ),
        ]));
        let error = world.deploy(&app).unwrap_err().to_string();
        assert!(
            error.contains("Data") && error.contains("allowing adoption"),
            "{error}"
        );
        assert!(world.cloud.get("original").is_some());
        assert_eq!(world.cloud.get("target-1").unwrap().owner, None);

        app["resources"][1]["adopt"] = json!(true);
        world.deploy(&app).unwrap();
        assert_eq!(
            world.cloud.get("target-1").unwrap().owner.as_deref(),
            Some("test")
        );
        assert!(world.cloud.get("original").is_none());
    }
}

fn protected(name: &str) -> Value {
    let mut doc = named(name);
    doc["resources"][0]["protect"] = json!(true);
    doc
}

#[test]
fn protection_must_be_removed_in_a_separate_successful_deploy() {
    let world = World::new();
    let original = named("original");
    world.deploy(&original).unwrap();
    let enable = world.plan(&protected("original")).unwrap();
    assert_eq!(enable.change("Data").unwrap().action, Action::Noop);
    assert!(!enable.is_noop(), "changing protection needs review");
    assert!(enable.to_string().contains("enable deletion protection"));
    world.deploy(&protected("original")).unwrap();
    world.cloud.clear_log();

    for doc in [
        protected("other"),
        named("other"),
        document(json!([widget("Unrelated", json!({}))])),
    ] {
        let error = world.deploy(&doc).unwrap_err().to_string();
        assert!(
            error.contains("Data") && error.contains("protected"),
            "{error}"
        );
    }
    assert_destroy_protected(&world);
    assert!(world.cloud.log().is_empty());
    assert_eq!(world.cloud.names(), ["original"]);

    let disable = world.plan(&original).unwrap();
    assert!(!disable.is_noop());
    assert!(disable.to_string().contains("disable deletion protection"));
    world.deploy(&original).unwrap();
    assert!(world.plan(&original).unwrap().is_noop());
    world.deploy(&named("other")).unwrap();
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

#[test]
fn protection_on_the_new_declaration_also_refuses_replacement() {
    let world = World::new();
    world.deploy(&named("original")).unwrap();
    assert!(world.plan(&protected("other")).is_err());
    assert_eq!(world.cloud.names(), ["original"]);
}

#[test]
fn a_failed_update_cannot_drop_protection() {
    let world = World::new();
    world.deploy(&protected("original")).unwrap();
    let mut doc = named("original");
    doc["resources"][0]["props"]["size"] = json!(9);
    world.cloud.fail(&["Data"]);
    assert!(world.deploy(&doc).is_err());
    assert_destroy_protected(&world);
    world.cloud.fail(&[]);
    world.deploy(&doc).unwrap();
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

#[test]
fn a_late_replacement_cannot_override_protection_even_with_approval() {
    let world = World::new();
    world.deploy(&protected("original")).unwrap();
    world.cloud.state().foresees_nothing = true;
    let app = document(json!([
        widget("Data", json!({ "name": reference("Source", "name") })),
        widget("Source", json!({})),
    ]));
    assert!(
        world
            .plan(&app)
            .unwrap()
            .change("Data")
            .unwrap()
            .conditional
    );
    let error = world.deploy(&app).unwrap_err().to_string();
    assert!(error.contains("protected"), "{error}");
    assert!(world.cloud.get("original").is_some());
    assert_eq!(world.row("Data").unwrap().status(), Status::Live);
}

#[test]
fn removing_a_resource_whose_object_changed_hands_names_both_ways_out() {
    let world = World::new();
    world.deploy(&named("target")).unwrap();
    world.cloud.insert_foreign("target");
    world.cloud.clear_log();
    let error = world.destroy("unit").unwrap_err().to_string();
    assert!(
        error.ends_with(
            "Data no longer owns its object: something else holds it now, so it is not deleted. Give it back to Data, or leave it where it is. To leave it and forget Data, remove Data from the stage's state"
        ),
        "{error}"
    );
    assert!(
        world
            .cloud
            .log()
            .iter()
            .all(|call| !call.starts_with("delete")),
        "{:?}",
        world.cloud.log()
    );
    assert_eq!(world.cloud.get("target").unwrap().owner, None);
    let mut pending = json!(world.row("Data").unwrap());
    pending["status"] = json!({"pending":"update"});
    block_on(
        block_on(world.state.lock("test", "unit"))
            .unwrap()
            .put(&serde_json::from_value(pending).unwrap()),
    )
    .unwrap();
    let error = world.destroy("unit").unwrap_err().to_string();
    assert!(error.ends_with("Give it back to Data"), "{error}");
}

const OCCUPANT_STAYS: &str =
    "Its recorded object is gone and another stands in its place. That one stays.";

#[track_caller]
fn assert_nothing_deleted(world: &World) {
    assert!(
        world
            .cloud
            .log()
            .iter()
            .all(|call| !call.starts_with("delete")),
        "{:?}",
        world.cloud.log()
    );
}

#[test]
fn a_replaced_object_is_forgotten_on_removal_and_its_occupant_stays() {
    let empty = document(json!([]));
    for destroy in [false, true] {
        let world = World::new();
        world.deploy(&named("target")).unwrap();
        world.cloud.replace_by_hand("target");
        let occupant = world.cloud.get("target").unwrap();
        world.cloud.clear_log();

        let plan = world.plan(&empty).unwrap();
        assert_eq!(plan.change("Data").unwrap().action, Action::Forget);
        let text = plan.to_string();
        assert!(
            text.contains("- Data (Test.Widget) retained\n")
                && text.contains(&format!("    {OCCUPANT_STAYS}\n"))
                && !text.contains("delete"),
            "{text}"
        );
        let done = if destroy {
            world.destroy("unit")
        } else {
            world.deploy(&empty)
        }
        .unwrap();
        assert_eq!(done.action("Data"), Some(Action::Forget));
        assert_nothing_deleted(&world);
        assert!(world.row("Data").is_none());
        assert_eq!(world.cloud.get("target"), Some(occupant));
    }
}

#[test]
fn a_generation_never_confirmed_is_forgotten_when_nothing_shows_the_object_at_its_address_is_ours()
{
    let empty = document(json!([]));
    let world = World::new();
    world.deploy(&named("target")).unwrap();
    let mut pending = json!(world.row("Data").unwrap());
    pending["status"] = json!({"pending":"create"});
    pending["current"]["attrs"] = Value::Null;
    block_on(
        block_on(world.state.lock("test", "unit"))
            .unwrap()
            .put(&serde_json::from_value(pending).unwrap()),
    )
    .unwrap();
    world.cloud.insert_foreign("target");
    world.cloud.clear_log();

    let plan = world.plan(&empty).unwrap();
    let change = plan.change("Data").unwrap();
    assert_eq!(change.action, Action::Forget, "{plan}");
    assert!(
        plan.to_string().contains(
            "    No object was ever confirmed for it, and nothing shows that the one at its address is this stack's. That one stays.\n"
        ),
        "{plan}"
    );
    let (_, saved) = block_on(world.engine().save(&Document::read(&empty).unwrap())).unwrap();
    assert!(saved.effects().is_empty());
    let done = world.deploy(&empty).unwrap();
    assert_eq!(done.action("Data"), Some(Action::Forget));
    assert_nothing_deleted(&world);
    assert!(world.row("Data").is_none());
    assert_eq!(world.cloud.get("target").unwrap().owner, None);
}

#[test]
fn a_copy_with_this_resources_marks_needs_adopt_and_never_loops() {
    let mut world = World::new();
    let resized = document(json!([widget(
        "Data",
        json!({ "name": "target", "size": 2 })
    )]));
    world.deploy(&named("target")).unwrap();
    let ours = world.cloud.get("target").unwrap();
    world.cloud.replace_by_hand("target");
    {
        let mut cloud = world.cloud.state();
        let copy = cloud.widgets.get_mut("target").unwrap();
        copy.owner = ours.owner.clone();
        copy.writer = ours.writer.clone();
    }
    world.cloud.clear_log();
    for error in [
        world.plan(&resized).map(drop).unwrap_err(),
        world.deploy(&resized).map(drop).unwrap_err(),
    ] {
        assert_eq!(
            error.to_string(),
            "Data: its recorded object is gone and another is in its place: it already exists and has no ownership record in this state; deploy allowing adoption to take it over"
        );
    }
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());

    world.options.adopt = true;
    let plan = world.plan(&resized).unwrap();
    assert!(plan.change("Data").unwrap().adopting, "{plan}");
    world.deploy(&resized).unwrap();
    world.options.adopt = false;
    assert!(world.plan(&resized).unwrap().is_noop());
    assert_eq!(world.cloud.get("target").unwrap().size, 2);
}

#[test]
fn a_missing_object_that_comes_back_before_the_write_is_planned_again() {
    let world = World::new();
    let resized = document(json!([widget(
        "Data",
        json!({ "name": "target", "size": 2 })
    )]));
    world.deploy(&named("target")).unwrap();
    let rows = world.rows("unit");
    let ours = world.cloud.state().widgets.remove("target").unwrap();
    let plan = world.plan(&resized).unwrap();
    assert_eq!(
        plan.change("Data").unwrap().action,
        Action::Create,
        "{plan}"
    );
    world.cloud.clear_log();

    let back = Meanwhile(
        |_: &Plan| {
            world
                .cloud
                .state()
                .widgets
                .insert("target".to_owned(), ours.clone());
        },
        true,
    );
    let error = world.deploy_with(&resized, &back).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Conflict, "{error}");
    assert_eq!(
        error.to_string(),
        "Data: the missing object reappeared. Plan again"
    );
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
    assert_eq!(world.cloud.get("target").unwrap(), ours);
    assert_eq!(world.rows("unit"), rows);
    let plan = world.plan(&resized).unwrap();
    assert_eq!(
        plan.change("Data").unwrap().action,
        Action::Update,
        "{plan}"
    );
}

#[test]
fn an_object_that_cannot_be_made_again_says_whether_another_stands_in_its_place() {
    for (replaced, protect) in [(false, false), (true, false), (false, true), (true, true)] {
        let world = World::new();
        world.cloud.state().irreplaceable = true;
        let app = if protect {
            protected("target")
        } else {
            named("target")
        };
        world.deploy(&app).unwrap();
        if replaced {
            world.cloud.replace_by_hand("target");
        } else {
            world.cloud.state().widgets.clear();
        }
        let occupied = if replaced {
            ", and another object stands at its address"
        } else {
            ""
        };
        let open = match (protect, replaced) {
            (false, _) => {
                "Restore the original object or rotate to a new name before deploying".to_owned()
            }
            (true, true) => "Restore the original object. While Data is protected, a new name is not open to it. To leave it and forget Data, remove Data from the stage's state".to_owned(),
            (true, false) => "Restore the original object. While Data is protected, a new name is not open to it. To forget Data, remove Data from the stage's state".to_owned(),
        };
        assert_eq!(
            world.plan(&app).unwrap_err().to_string(),
            format!("Data: its object disappeared{occupied}. {open}")
        );
        assert_eq!(
            block_on(
                world
                    .engine()
                    .repair("test", "unit", &spelter_engine::ApprovePlanned)
            )
            .unwrap_err()
            .to_string(),
            format!("Data: its object disappeared{occupied}. {open}")
        );
    }
}

#[test]
fn nothing_is_planned_against_a_recorded_object_that_is_gone() {
    let mut world = World::new();
    world.deploy(&named("target")).unwrap();
    world.cloud.replace_by_hand("target");
    world.options.adopt = true;
    let resized = document(json!([widget(
        "Data",
        json!({ "name": "target", "size": 2 })
    )]));
    let plan = world.plan(&resized).unwrap();
    assert!(plan.change("Data").unwrap().adopting, "{plan}");
    let cloud = world.cloud.state();
    assert!(
        cloud.planned_with_prior.is_empty(),
        "{:?}",
        cloud.planned_with_prior
    );
}

#[test]
fn a_declaration_that_moves_away_from_a_replaced_object_is_made_at_its_new_address() {
    for adopt in [false, true] {
        let mut world = World::new();
        world.deploy(&named("target")).unwrap();
        world.cloud.replace_by_hand("target");
        {
            let mut cloud = world.cloud.state();
            let held = cloud.widgets.get_mut("target").unwrap();
            held.owner = Some("shop".into());
            held.writer = Some("theirs".into());
        }
        let occupant = world.cloud.get("target").unwrap();
        world.options.adopt = adopt;
        let plan = world.plan(&named("elsewhere")).unwrap();
        let change = plan.change("Data").unwrap();
        assert_eq!(change.action, Action::Replace, "{plan}");
        assert_eq!(
            change.removals[0].disposition,
            Disposition::Forget,
            "{plan}"
        );
        world.deploy(&named("elsewhere")).unwrap();
        assert!(world.cloud.get("elsewhere").is_some());
        assert_eq!(world.cloud.get("target"), Some(occupant));
        assert!(world.plan(&named("elsewhere")).unwrap().is_noop());
    }
}

#[test]
fn a_resource_that_cannot_be_made_again_rotates_to_a_new_name_when_its_object_is_gone() {
    for replaced in [false, true] {
        let world = World::new();
        world.cloud.state().irreplaceable = true;
        world.deploy(&named("target")).unwrap();
        if replaced {
            world.cloud.replace_by_hand("target");
        } else {
            world.cloud.state().widgets.clear();
        }
        assert!(world.plan(&named("target")).is_err());
        let plan = world.plan(&named("rotated")).unwrap();
        assert_eq!(
            plan.change("Data").unwrap().action,
            Action::Replace,
            "{plan}"
        );
        world.deploy(&named("rotated")).unwrap();
        assert!(world.cloud.get("rotated").is_some());
        assert!(world.plan(&named("rotated")).unwrap().is_noop());
    }
}

#[test]
fn a_delete_first_replacement_over_a_replaced_object_is_made_in_place() {
    let mut world = World::new();
    world.cloud.state().delete_first = true;
    let declared = |region: &str| {
        document(json!([widget(
            "Data",
            json!({ "name": "target", "region": region })
        )]))
    };
    world.deploy(&declared("eu")).unwrap();
    world.cloud.replace_by_hand("target");
    let error = world.plan(&declared("west")).unwrap_err().to_string();
    assert!(
        error.contains("its recorded object is gone and another is in its place")
            && error.contains("adoption to take it over"),
        "{error}"
    );
    world.options.adopt = true;
    let plan = world.plan(&declared("west")).unwrap();
    let change = plan.change("Data").unwrap();
    assert_eq!(change.action, Action::Create, "{plan}");
    assert!(change.adopting, "{plan}");
    world.deploy(&declared("west")).unwrap();
    assert_eq!(world.cloud.get("target").unwrap().region, "west");
    world.options.adopt = false;
    assert!(world.plan(&declared("west")).unwrap().is_noop());
}

#[test]
fn a_replaced_older_generation_is_forgotten_during_a_replacement_and_a_cleanup() {
    for leftover in [false, true] {
        let world = World::new();
        world.deploy(&named("one")).unwrap();
        if leftover {
            world.cloud.state().refuse_delete = true;
            assert!(world.deploy(&named("two")).is_err());
            assert_eq!(world.row("Data").unwrap().retired().len(), 1);
            world.cloud.state().refuse_delete = false;
        }
        world.cloud.replace_by_hand("one");
        let occupant = world.cloud.get("one").unwrap();
        world.cloud.clear_log();
        let plan = world.plan(&named("two")).unwrap();
        let change = plan.change("Data").unwrap();
        let removal = change
            .removals
            .iter()
            .find(|r| r.target.as_deref() == Some("one"));
        assert_eq!(removal.unwrap().disposition, Disposition::Forget, "{plan}");
        assert!(
            plan.to_string()
                .contains(&format!("    forget \"one\"\n    {OCCUPANT_STAYS}\n")),
            "{plan}"
        );
        world.deploy(&named("two")).unwrap();
        assert_nothing_deleted(&world);
        assert!(world.row("Data").unwrap().retired().is_empty());
        assert_eq!(world.cloud.get("one"), Some(occupant));
        assert!(world.plan(&named("two")).unwrap().is_noop());
    }
}

#[test]
fn a_replaced_object_under_an_interrupted_update_or_removal() {
    let resized = document(json!([widget(
        "Data",
        json!({ "name": "target", "size": 2 })
    )]));
    for step in ["update", "delete"] {
        let world = World::new();
        world.deploy(&named("target")).unwrap();
        let mut pending = json!(world.row("Data").unwrap());
        pending["status"] = json!({ "pending": step });
        block_on(
            block_on(world.state.lock("test", "unit"))
                .unwrap()
                .put(&serde_json::from_value(pending).unwrap()),
        )
        .unwrap();
        world.cloud.replace_by_hand("target");
        let occupant = world.cloud.get("target").unwrap();
        world.cloud.clear_log();
        let error = world.deploy(&resized).unwrap_err().to_string();
        assert!(
            error.contains("its recorded object is gone and another is in its place")
                && error.contains("adoption"),
            "{step}: {error}"
        );
        assert!(
            world.cloud.log().is_empty(),
            "{step}: {:?}",
            world.cloud.log()
        );
        let done = world.deploy(&document(json!([]))).unwrap();
        assert_eq!(done.action("Data"), Some(Action::Forget), "{step}");
        assert_nothing_deleted(&world);
        assert!(world.row("Data").is_none());
        assert_eq!(world.cloud.get("target"), Some(occupant));
    }
}

#[test]
fn a_deletion_whose_object_is_replaced_while_the_run_deletes_refuses_and_deletes_nothing_of_it() {
    let mut world = World::new();
    world.options.concurrency = 1;
    let both = document(json!([
        widget("Alpha", json!({ "name": "alpha" })),
        widget("Beta", json!({ "name": "beta" })),
    ]));
    world.deploy(&both).unwrap();
    world.cloud.state().replace_while_deleting = Some(("Alpha".into(), "beta".into()));
    let error = world.deploy(&document(json!([]))).unwrap_err().to_string();
    assert!(
        error.contains(
            "Beta: its recorded object was replaced after the plan was made, so nothing is deleted. Plan again to forget it"
        ),
        "{error}"
    );
    assert!(world.cloud.get("beta").is_some());
    assert!(world.row("Beta").is_some());
}

#[test]
fn drift_reports_a_replaced_object_as_replaced() {
    let world = World::new();
    world.deploy(&named("target")).unwrap();
    world.cloud.replace_by_hand("target");
    let report = block_on(world.engine().drift("test", "unit")).unwrap();
    assert_eq!(report.resources["Data"], Drift::Replaced);
    assert_eq!(report.exit_code(), 2);

    let world = World::new();
    world.deploy(&named("target")).unwrap();
    world.cloud.insert_foreign("target");
    let report = block_on(world.engine().drift("test", "unit")).unwrap();
    assert_eq!(report.resources["Data"], Drift::Unowned);
}

#[test]
fn a_saved_removal_reviewed_before_a_replacement_is_refused_and_a_new_one_forgets() {
    let world = World::new();
    world.deploy(&named("target")).unwrap();
    let empty = Document::read(&document(json!([]))).unwrap();
    let (_, stale) = block_on(world.engine().save(&empty)).unwrap();
    world.cloud.replace_by_hand("target");
    let occupant = world.cloud.get("target").unwrap();
    world.cloud.clear_log();

    let error = block_on(world.engine().apply_saved(&stale, stale.digest(), false))
        .unwrap_err()
        .to_string();
    assert!(error.contains("Plan again"), "{error}");
    assert!(world.row("Data").is_some());

    let (plan, saved) = block_on(world.engine().save(&empty)).unwrap();
    assert_eq!(plan.change("Data").unwrap().action, Action::Forget);
    assert!(saved.effects().is_empty());
    let (_, receipt) = block_on(world.engine().apply_saved(&saved, saved.digest(), false)).unwrap();
    saved.verify_receipt(&receipt).unwrap();
    assert!(receipt.effects.is_empty());
    assert!(world.row("Data").is_none());
    assert_eq!(world.cloud.get("target"), Some(occupant));
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
}

#[test]
fn a_resumed_saved_plan_never_forgets_what_its_review_showed_deleted() {
    let world = World::new();
    world
        .deploy(&document(json!([widget("Old", json!({ "name": "old" }))])))
        .unwrap();
    let next = Document::read(&document(json!([widget("New", json!({ "name": "new" }))]))).unwrap();
    let (_, saved) = block_on(world.engine().save(&next)).unwrap();
    world.cloud.state().refuse_delete = true;
    assert!(block_on(world.engine().apply_saved(&saved, saved.digest(), false)).is_err());
    assert!(world.cloud.get("new").is_some() && world.cloud.get("old").is_some());
    world.cloud.state().refuse_delete = false;
    world.cloud.replace_by_hand("old");
    let occupant = world.cloud.get("old").unwrap();
    world.cloud.clear_log();
    let error = block_on(world.engine().apply_saved(&saved, saved.digest(), false))
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "Old: its recorded object was replaced after the plan was made. Plan again"
    );
    assert!(world.row("Old").is_some());
    assert_eq!(world.cloud.get("old"), Some(occupant));
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
}

#[test]
fn a_removal_approved_before_a_replacement_stops_and_deletes_nothing() {
    let world = World::new();
    world.deploy(&named("target")).unwrap();
    let replace = Meanwhile(
        |_: &Plan| {
            world.cloud.replace_by_hand("target");
            world.cloud.clear_log();
        },
        false,
    );
    let error = world
        .deploy_with(&document(json!([])), &replace)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "Data: its recorded object was replaced after the plan was made. Plan again"
    );
    assert_nothing_deleted(&world);
    assert!(world.row("Data").is_some());
}

fn taken(world: &World, amend: bool) -> Meanwhile<impl Fn(&Plan) + Send + Sync + '_> {
    Meanwhile(
        move |_: &Plan| {
            world.cloud.insert_foreign("target");
            world.cloud.clear_log();
        },
        amend,
    )
}

#[test]
fn a_replacement_rechecks_a_name_taken_after_planning() {
    let world = World::new();
    world.cloud.state().delete_first = true;
    world.deploy(&named("original")).unwrap();
    let error = world
        .deploy_with(&named("target"), &taken(&world, true))
        .unwrap_err();
    assert!(error.to_string().contains("allowing adoption"));
    assert!(world.cloud.log().is_empty());
    assert_eq!(world.row("Data").unwrap().status(), Status::Live);
}

#[test]
fn permission_to_adopt_does_not_approve_an_undisclosed_transfer() {
    for replacing in [false, true] {
        let mut world = World::new();
        world.options.adopt = true;
        if replacing {
            world.cloud.state().delete_first = true;
            world.deploy(&named("original")).unwrap();
        }
        let before = world.row("Data");
        let err = world
            .deploy_with(&named("target"), &taken(&world, false))
            .unwrap_err();
        assert!(err.to_string().contains("review the adoption"), "{err}");
        assert!(world.cloud.log().is_empty());
        assert_eq!(world.row("Data"), before);
        let fresh = world.plan(&named("target")).unwrap();
        let disclosed = fresh.change("Data").unwrap();
        assert!(disclosed.adopting);
        if replacing {
            assert_eq!(disclosed.action, Action::Replace);
            assert!(fresh.to_string().contains("adopting an existing target"));
        } else {
            assert_eq!(disclosed.action, Action::Adopt);
        }
        world
            .deploy_with(&named("target"), &ApprovePlanned)
            .unwrap();
        assert_eq!(world.cloud.names(), ["target"]);
    }
}

#[test]
fn a_failed_attempt_does_not_claim_a_later_unowned_object() {
    let world = World::new();
    world.deploy(&named("original")).unwrap();
    world.cloud.fail(&["Data"]);
    assert!(world.deploy(&named("target")).is_err());
    world.cloud.fail(&[]);
    world.cloud.insert_foreign("target");

    let error = world.deploy(&named("target")).unwrap_err();
    assert!(error.to_string().contains("allowing adoption"));
    world.deploy(&named("original")).unwrap();
    assert_eq!(world.cloud.names(), ["original", "target"]);
    assert_eq!(world.cloud.get("target").unwrap().owner, None);
}

#[test]
fn returning_to_a_confirmed_name_cancels_its_pending_cleanup() {
    let world = World::new();
    world.deploy(&named("original")).unwrap();
    let mut second = named("target");
    second["resources"]
        .as_array_mut()
        .unwrap()
        .push(widget("Other", json!({"label": reference("Data", "name")})));
    world.cloud.fail(&["Other"]);
    assert!(world.deploy(&second).is_err());
    assert_eq!(world.cloud.names(), ["original", "target"]);
    world.cloud.fail(&[]);
    world.deploy(&named("original")).unwrap();
    assert_eq!(world.cloud.names(), ["original"]);
    assert!(world.row("Data").unwrap().retired().is_empty());
}

#[test]
fn an_unsuccessful_adoption_does_not_authorize_deletion() {
    let mut world = World::new();
    world.cloud.insert_foreign("target");
    world.cloud.fail(&["Data"]);
    world.options.adopt = true;
    assert!(world.deploy(&named("target")).is_err());
    world.destroy("unit").unwrap();
    assert_eq!(world.cloud.get("target").unwrap().owner, None);
    assert!(world.row("Data").is_none());
}

#[test]
fn a_replacement_at_the_same_address_needs_delete_first_and_cannot_retain() {
    for delete_first in [false, true] {
        let world = World::new();
        world.cloud.state().delete_first = delete_first;
        world.deploy(&named("fixed")).unwrap();
        let mut changed = named("fixed");
        changed["resources"][0]["props"]["region"] = json!("us");
        changed["resources"][0]["retain"] = json!(true);
        world.cloud.clear_log();
        assert!(
            world
                .plan(&changed)
                .unwrap_err()
                .to_string()
                .contains(if delete_first {
                    "keeps it on removal"
                } else {
                    "overwrite"
                })
        );
        changed["resources"][0]["retain"] = json!(false);
        if delete_first {
            world.deploy(&changed).unwrap();
            assert_eq!(world.cloud.log(), ["delete Data", "create Data"]);
            assert!(world.cloud.state().applied_with_attrs.is_empty());
            assert!(world.plan(&changed).unwrap().is_noop());
        } else {
            assert!(
                world
                    .plan(&changed)
                    .unwrap_err()
                    .to_string()
                    .contains("overwrite")
            );
            assert!(world.cloud.log().is_empty());
        }
    }
}

#[test]
fn the_resource_adoption_policy_wins_over_the_deploy_flag() {
    for delete_first in [false, true] {
        let mut world = World::new();
        world.cloud.state().delete_first = delete_first;
        world.deploy(&named("original")).unwrap();
        world.cloud.insert_foreign("target");
        world.cloud.clear_log();
        let mut target = named("target");
        target["resources"][0]["adopt"] = json!(false);
        world.options.adopt = true;
        let error = world.deploy(&target).unwrap_err().to_string();
        assert!(error.contains("disabled"), "{error}");
        assert!(world.cloud.log().is_empty());

        target["resources"][0]["adopt"] = json!(true);
        world.options.adopt = false;
        world.deploy(&target).unwrap();
        assert_eq!(world.cloud.names(), ["target"]);
        assert_eq!(
            world.cloud.get("target").unwrap().owner.as_deref(),
            Some("test")
        );
        assert_eq!(world.cloud.state().applied_with_attrs, ["Data"]);
    }
}

#[test]
fn protection_keeps_the_current_object_while_previous_generations_drain() {
    for update in [false, true] {
        let world = World::new();
        world.deploy(&named("original")).unwrap();
        let mut target = named("target");
        target["resources"]
            .as_array_mut()
            .unwrap()
            .push(widget("Other", json!({"label": reference("Data", "name")})));
        world.cloud.fail(&["Other"]);
        assert!(world.deploy(&target).is_err());
        assert_eq!(world.cloud.names(), ["original", "target"]);
        world.cloud.fail(&[]);
        let mut keep = protected("target");
        if update {
            keep["resources"][0]["props"]["size"] = json!(3);
        }
        world.deploy(&keep).unwrap();
        assert_eq!(world.cloud.names(), ["target"]);
        assert!(world.row("Data").unwrap().retired().is_empty());
        assert_destroy_protected(&world);
    }
}

#[test]
fn protection_also_covers_an_update_that_has_not_finished() {
    let world = World::new();
    world.deploy(&named("original")).unwrap();
    let mut doc = protected("original");
    doc["resources"][0]["props"]["size"] = json!(9);
    world.cloud.fail(&["Data"]);
    assert!(world.deploy(&doc).is_err());
    assert_eq!(
        world.row("Data").unwrap().status(),
        Status::Pending(Step::Update)
    );
    assert_destroy_protected(&world);
    world.cloud.fail(&[]);
    world.deploy(&named("original")).unwrap();
    world.destroy("unit").unwrap();
    assert!(world.cloud.names().is_empty());
}

#[test]
fn an_in_memory_plan_rechecks_all_credential_fingerprints_before_any_write() {
    for output_only in [false, true] {
        let world = World::keyed();
        let credential = json!({"$secret":"TOKEN"});
        let app = if output_only {
            document_with(
                json!([widget("First", json!({}))]),
                json!({"value":credential}),
            )
        } else {
            document(json!([
                widget("First", json!({})),
                widget(
                    "Last",
                    json!({"token":credential, "label":reference("First","name")})
                )
            ]))
        };
        world.secret("TOKEN", "before-review");
        let rotated = Meanwhile(|_: &Plan| world.secret("TOKEN", "after-review"), true);
        let result = world.deploy_with(&app, &rotated);
        let Err(error) = result else {
            panic!("approved stale credential material")
        };
        assert_eq!(error.kind(), ErrorKind::Conflict);
        let message = error.to_string();
        assert!(message.contains("TOKEN"));
        assert!(!message.contains("before-review") && !message.contains("after-review"));
        assert!(world.cloud.log().is_empty());
        assert!(world.rows("unit").is_empty());
        world.deploy(&app).unwrap();
    }
}

#[test]
fn plans_distinguish_retention_from_both_orders_of_destructive_replacement() {
    for (retain, delete_first, action, phrase) in [
        (
            false,
            true,
            "before_replacement",
            "delete before replacement",
        ),
        (false, false, "after_deployment", "delete after deployment"),
        (true, false, "retain", "retained"),
    ] {
        let world = World::new();
        world.cloud.state().delete_first = delete_first;
        world.deploy(&named("previous")).unwrap();
        let mut updated = named("next");
        updated["resources"][0]["retain"] = json!(retain);
        let plan = world.plan(&updated).unwrap();
        let changes = serde_json::to_value(&plan).unwrap();
        let removal = &changes["changes"][0]["removals"][0];
        let display = plan.to_string();
        assert!(
            display.contains(&format!("{phrase} \"previous\"")),
            "{display}"
        );
        assert_eq!(removal["disposition"], action);
        assert_eq!(removal["target"], "previous");
        let (_, saved) = block_on(world.engine().save(&Document::read(&updated).unwrap())).unwrap();
        let deleted: Vec<_> = saved
            .effects()
            .into_iter()
            .filter(|e| e.action == Action::Delete)
            .collect();
        assert_eq!(deleted.len(), usize::from(!retain));
        if let Some(old) = deleted.first() {
            assert_eq!(old.target, "previous");
            assert_eq!(old.delete_first, delete_first);
            assert_eq!(removal["instance"], old.instance);
        }
    }
}

#[test]
fn a_late_decision_cannot_silently_move_deletion_ahead_of_replacement() {
    let world = World::new();
    world.cloud.state().foresees_nothing = true;
    let app = |region: &str| {
        document(json!([
            widget("Base", json!({"region": region})),
            widget(
                "User",
                json!({"region": region, "label":reference("Base", "name")})
            ),
        ]))
    };
    world.deploy(&app("eu")).unwrap();
    let before = world.row("User").unwrap();
    let plan = world.plan(&app("us")).unwrap();
    assert_eq!(plan.change("User").unwrap().action, Action::Replace);
    assert!(!plan.to_string().contains("delete before replacement"));
    let reordered = Meanwhile(
        |_: &Plan| {
            world.cloud.clear_log();
            world.cloud.state().delete_first = true;
        },
        false,
    );
    let error = world
        .deploy_with(&app("us"), &reordered)
        .unwrap_err()
        .to_string();
    assert!(error.contains("delete before replacement"), "{error}");
    assert_eq!(world.row("User").unwrap(), before);
    assert!(!world.cloud.log().iter().any(|entry| entry == "delete User"));
}

#[test]
fn repair_distinguishes_an_owned_update_from_a_missing_generation() {
    let world = World::new();
    let app = document(json!([widget("Main", json!({"name":"main","size":3}))]));
    world.deploy(&app).unwrap();
    let original = world.row("Main").unwrap();
    world.cloud.state().widgets.get_mut("main").unwrap().size = 8;
    block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
    .unwrap();
    assert_eq!(world.cloud.state().updates_with_prior, ["Main"]);
    assert_eq!(world.cloud.get("main").unwrap().size, 3);

    world.cloud.state().widgets.clear();
    world.cloud.fail(&["Main"]);
    assert!(
        block_on(
            world
                .engine()
                .repair("test", "unit", &spelter_engine::ApprovePlanned)
        )
        .is_err()
    );
    let pending = world.row("Main").unwrap();
    assert_eq!(pending.status(), Status::Pending(Step::Create));
    assert_eq!(pending.current().instance(), original.current().instance());
    assert!(pending.current().attrs().is_none());
    world.cloud.fail(&[]);
    world.deploy(&app).unwrap();
    assert!(world.plan(&app).unwrap().is_noop());
}

#[test]
fn an_undeclared_private_forecast_requires_a_key_before_create_or_update() {
    for existing in [false, true] {
        let world = World::new();
        if existing {
            world
                .deploy(&document(json!([widget("Main", json!({"size":1}))])))
                .unwrap();
        }
        let rows = world.rows("unit");
        world.cloud.clear_log();
        world.cloud.state().forecasts_secret = true;
        let app = document(json!([widget("Main", json!({"size":2}))]));
        let error = world.plan(&app).unwrap_err().to_string();
        assert!(error.contains("Stack::state_key"), "{error}");
        assert!(!error.contains("generated-value"));
        assert!(world.deploy(&app).is_err());
        assert_eq!(world.rows("unit"), rows);
        assert!(world.cloud.log().is_empty());
    }
}

#[test]
fn repair_checks_private_forecasts_before_writing_intent() {
    let world = World::new();
    let app = document(json!([widget("Main", json!({"name":"main","size":3}))]));
    world.deploy(&app).unwrap();
    let rows = world.rows("unit");
    world.cloud.clear_log();
    world.cloud.state().widgets.get_mut("main").unwrap().size = 8;
    world.cloud.state().forecasts_secret = true;
    let err = block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
    .unwrap_err();
    assert!(err.to_string().contains("Stack::state_key"));
    assert_eq!(world.rows("unit"), rows);
    assert_eq!(world.cloud.get("main").unwrap().size, 8);
}

#[test]
fn rename_preserves_the_physical_name_of_a_replacement_awaiting_cleanup() {
    let world = World::new();
    let app = |id: &str, region: &str| {
        let mut data = widget(id, json!({"region":region}));
        if id == "New" {
            data["renamedFrom"] = json!(["Old"]);
        }
        document(json!([
            data,
            widget("Client", json!({"label":reference(id, "name")}))
        ]))
    };
    world.deploy(&app("Old", "eu")).unwrap();
    let old = world.row("Old").unwrap();
    let original = old.current().attrs().unwrap()["name"].as_str().unwrap();
    world.cloud.fail(&["Client"]);
    assert!(world.deploy(&app("Old", "us")).is_err());
    let replacing = world.row("Old").unwrap();
    assert_eq!(replacing.status(), Status::Live);
    assert_eq!(replacing.retired()[0].instance(), old.current().instance());
    assert!(world.cloud.get(original).is_some());
    let current = replacing.current().attrs().unwrap()["name"]
        .as_str()
        .unwrap();
    world.cloud.fail(&[]);
    let moved = app("New", "us");
    world.deploy(&moved).unwrap();
    assert!(world.cloud.get(original).is_none());
    assert!(world.cloud.get(current).is_some());
    assert_eq!(world.cloud.names().len(), 2);
    assert!(world.row("New").unwrap().retired().is_empty());
    assert!(world.plan(&moved).unwrap().is_noop());
}

#[test]
fn a_plan_says_each_thing_under_a_change_once_from_one_list() {
    let world = World::new();
    let archive = |name: &str, code: &str, retain: bool, note: Option<&str>| {
        let mut props = json!({"name": name, "code": code, "holds": "every record in it"});
        if let Some(note) = note {
            props["note"] = json!(note);
        }
        let mut archive = widget("Archive", props);
        archive["retain"] = json!(retain);
        archive
    };
    let expect = |doc: &Value, expected: &str| {
        let text = world.plan(doc).unwrap().to_string();
        let shown: Vec<_> = text
            .lines()
            .filter(|line| !line.contains("permissions"))
            .collect();
        assert_eq!(shown.join("\n"), expected, "{text}");
        world.deploy(doc).unwrap();
    };
    expect(
        &document(json!([archive("one", "aaa", true, None)])),
        "Plan: 1 to create\n\n+ Archive (Test.Widget)\n    retained on removal\n    target \"one\"\n    + code: \"aaa\"\n    + holds: \"every record in it\"\n    + name: \"one\"",
    );
    expect(
        &document(json!([archive(
            "one",
            "bbb",
            true,
            Some("its address changes")
        )])),
        "Plan: 1 to update\n\n~ Archive (Test.Widget)\n    target \"one\"\n    ~ code: \"aaa\" → \"bbb\"\n    + note: \"its address changes\"\n    code changed\n    its address changes",
    );
    expect(
        &document(json!([archive(
            "one",
            "bbb",
            false,
            Some("its address changes")
        )])),
        "Plan: 1 state change(s)\n\n• Archive (Test.Widget)\n    deleted on removal\n    target \"one\"\n    removing it then also deletes every record in it",
    );
    expect(
        &document(json!([archive("two", "bbb", false, None)])),
        "Plan: 1 to replace\n\n± Archive (Test.Widget)\n    target \"two\"\n    ~ name: \"one\" → \"two\"\n    - note: \"its address changes\"\n    delete after deployment \"one\"\n    this also deletes every record in it; none of it is copied to the replacement",
    );
    let mut records = archive("two", "bbb", false, None);
    records["id"] = json!("Records");
    records["renamedFrom"] = json!(["Archive"]);
    expect(
        &document(json!([records.clone()])),
        "Plan: 1 to update\n\n~ Records (Test.Widget)\n    renamed from Archive\n    target \"two\"",
    );
    records["retain"] = json!(true);
    expect(
        &document(json!([records])),
        "Plan: 1 state change(s)\n\n• Records (Test.Widget)\n    retained on removal\n    target \"two\"",
    );
    expect(
        &document(json!([])),
        "Plan: 1 to forget\n\n- Records (Test.Widget) retained\n    target \"two\"",
    );

    let world = World::new();
    world.cloud.state().foresees_nothing = true;
    let app = |region: &str| {
        document(json!([
            widget(
                "Base",
                json!({ "region": region, "holds": "every record in it" })
            ),
            widget("User", json!({ "region": reference("Base", "name") })),
        ]))
    };
    world.deploy(&app("eu")).unwrap();
    world.deploy_with(&app("us"), &ApprovePlanned).unwrap_err();
    let plan = world.plan(&document(json!([]))).unwrap();
    let change = plan.change("Base").unwrap();
    assert_eq!(change.leftovers, 1);
    let current = change.target.clone().unwrap();
    let left = change.removals[0].target.clone().unwrap();
    assert_ne!(current, left);
    let text = plan.to_string();
    let base = &text[text.find("- Base").unwrap()..text.find("- User").unwrap()];
    assert_eq!(
        base,
        format!(
            "- Base (Test.Widget)\n    target {current:?}\n    delete after deployment {left:?}\n    this also deletes every record in it\n"
        ),
        "{text}"
    );
}

#[test]
fn a_resource_cannot_be_replaced_by_its_own_object_through_another_configuration() {
    let mut world = World::new();
    let mut east = spelter_engine::Providers::new();
    east.insert(
        "Test.Widget",
        Some("test-cloud"),
        Arc::new(world.cloud.clone()),
    );
    world
        .providers
        .configure(
            spelter_core::ProviderConfig {
                local: false,
                name: Some("east".into()),
            },
            east,
        )
        .unwrap();
    let data = |provider: Option<&str>| {
        let mut data = widget("Data", json!({"name": "fixed"}));
        if let Some(provider) = provider {
            data["provider"] = json!(provider);
        }
        document(json!([data]))
    };
    world.deploy(&data(Some("east"))).unwrap();
    world.cloud.clear_log();
    for adopt in [false, true] {
        world.options.adopt = adopt;
        let error = world.plan(&data(None)).unwrap_err().to_string();
        assert_eq!(
            error,
            "Data: it was deployed through the provider configuration \"east\", which reaches the same object as the default provider configuration, which it is declared with now. A change of configuration replaces a resource, and a replacement cannot be the object it replaces. Declare it with the provider configuration \"east\" again"
        );
        assert!(world.deploy(&data(None)).is_err());
    }
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
    assert!(world.plan(&data(Some("east"))).unwrap().is_noop());
}

#[test]
fn a_change_says_what_goes_before_content_that_changes_and_the_providers_note() {
    let world = World::new();
    let archive = |region: &str, code: &str| {
        document(json!([widget(
            "Archive",
            json!({"region": region, "code": code, "holds": "every record in it", "note": "its address changes"})
        )]))
    };
    world.deploy(&archive("eu", "aaa")).unwrap();
    let plan = world.plan(&archive("us", "bbb")).unwrap();
    let change = plan.change("Archive").unwrap();
    assert_eq!(
        change.lines,
        [
            Line::Goes {
                generation: change.removals[0].instance.clone(),
                what: Gone::Loses("every record in it".into()),
            },
            Line::Changed("code".into()),
            Line::Note("its address changes".into()),
        ]
    );
    let text = plan.to_string();
    let lines: Vec<&str> = text.lines().collect();
    let goes = lines
        .iter()
        .position(|l| l.contains("this also deletes"))
        .unwrap();
    let changed = lines.iter().position(|l| *l == "    code changed").unwrap();
    let note = lines
        .iter()
        .position(|l| *l == "    its address changes")
        .unwrap();
    assert!(goes < changed && changed < note, "{text}");
}

#[test]
fn a_providers_note_on_a_change_that_does_nothing_is_not_said() {
    let world = World::new();
    let site = |cosmetic: &str| {
        document(json!([widget(
            "Site",
            json!({"cosmetic": cosmetic, "note": "its public address changes"})
        )]))
    };
    world.deploy(&site("one")).unwrap();
    let plan = world.plan(&site("two")).unwrap();
    let change = plan.change("Site").unwrap();
    assert_eq!(change.action, Action::Noop);
    assert!(change.lines.is_empty(), "{:?}", change.lines);
    assert!(!plan.to_string().contains("public address"), "{plan}");
}

#[test]
fn a_deploy_rechecks_who_holds_an_address_with_the_rows_it_has_then() {
    let mut world = World::new();
    world
        .deploy(&document(json!([widget("Base", json!({"name": "base"}))])))
        .unwrap();
    let base = world.row("Base").unwrap().current().instance().to_owned();
    world.options.adopt = true;
    let app = document(json!([
        widget("Base", json!({"name": "base"})),
        widget("Copy", json!({"name": "copy"})),
    ]));
    let plan = world.plan(&app).unwrap();
    assert_eq!(plan.change("Copy").unwrap().action, Action::Create);
    let held = Meanwhile(
        |_: &Plan| world.cloud.insert_held("copy", "test", &base),
        true,
    );
    let error = world.deploy_with(&app, &held).unwrap_err().to_string();
    assert!(
        error.contains("it is held by Base, which the program declares too"),
        "{error}"
    );
    assert_eq!(world.cloud.get("copy").unwrap().label, "made by hand");
}

#[test]
fn a_retained_replacement_explains_the_provider_consequence_even_on_resume() {
    for resume in [false, true] {
        let world = World::new();
        world.cloud.state().delete_first = true;
        world.deploy(&named("fixed")).unwrap();
        let mut changed = named("fixed");
        changed["resources"][0]["props"]["region"] = json!("us");
        changed["resources"][0]["props"]["note"] = json!("Its cache will be cleared.");
        if resume {
            world.cloud.state().refuse_delete = true;
            assert!(
                world
                    .deploy(&changed)
                    .unwrap_err()
                    .to_string()
                    .contains("deletion interrupted")
            );
            assert_eq!(
                world.row("Data").unwrap().status(),
                Status::Pending(Step::Replace)
            );
            world.cloud.state().refuse_delete = false;
        }
        changed["resources"][0]["retain"] = json!(true);
        let refused = world.plan(&changed).unwrap_err().to_string();
        assert!(refused.contains("Replacing Data at the same address would delete it first. The program keeps it on removal, so it cannot be replaced. Its cache will be cleared. First allow deletion on removal for Data and deploy without replacing it. Then make the change that replaces it"),"{refused}");
        assert!(world.cloud.get("fixed").is_some());
    }
}

#[test]
fn every_attempt_of_an_update_checks_that_the_target_is_still_ours() {
    let mut world = World::new();
    let app = |size| document(json!([widget("Main", json!({"size":size,"name":"file"}))]));
    world.deploy(&app(1)).unwrap();
    world.cloud.state().not_ready.insert("Main".into(), 1);
    let cloud = world.cloud.clone();
    world.runtime = spelter_engine::Runtime::new(move |_| {
        cloud.insert_foreign("file");
        Box::pin(async {})
    });
    let error = world.deploy(&app(2)).unwrap_err().to_string();
    assert!(error.contains("lost its target or ownership"), "{error}");
    let after = world.cloud.get("file").unwrap();
    assert_eq!((after.owner, after.size), (None, 1));
}
