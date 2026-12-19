//! A Rust program, end to end: what it declares becomes a document, the
//! engine plans and applies it, and typed providers do the work.
//!
//! The engine has its own tests, driven by documents alone. These check the
//! Rust side: typed props and attributes, outputs, secrets, and resources
//! declared as types.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use common::{Cloud, Widget, app, options};
use spelter::prelude::*;
use spelter::serde_json::json;
use spelter::{Action, ErrorKind, LocalState, MemoryState, Options, StateStore, Status, Step};

fn setup() -> (Cloud, MemoryState) {
    (Cloud::default(), MemoryState::new())
}

#[tokio::test]
async fn one_computation_feeds_all_consumers_and_is_fresh_on_each_run() {
    let (cloud, state) = setup();
    let calls = Arc::new(AtomicU32::new(0));
    let counter = calls.clone();
    let build = spelter::Output::compute(move || {
        let version = counter.fetch_add(1, Ordering::SeqCst) + 1;
        async move { Ok(version) }
    });
    let app = app(&cloud, &state, move |cx| {
        let build = build.clone();
        async move {
            let a = cx.add(Widget::new("Site").size(&build));
            let b = cx.add(Widget::new("Assets").size(build.map(|n| n * 2)));
            Ok(outputs! { site:a.size, assets:b.size })
        }
    });
    app.document(&options()).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    app.plan(&options()).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let deployed = app.deploy(&options()).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(deployed.output::<u32>("site").unwrap(), 2);
    assert_eq!(deployed.output::<u32>("assets").unwrap(), 4);
    app.destroy(&options()).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn equal_build_requests_share_one_result_per_evaluation() {
    static RUNS: AtomicU32 = AtomicU32::new(0);
    #[derive(PartialEq, Eq)]
    struct Build(u32);
    impl spelter::Computation for Build {
        type Output = u32;
        async fn run(&self) -> Result<u32> {
            RUNS.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok(self.0)
        }
    }

    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        for (id, version) in [("A", 3), ("B", 3), ("A", 3), ("C", 4)] {
            cx.add(
                Widget::new(id)
                    .name(id.to_lowercase())
                    .size(Output::shared(Build(version))),
            );
        }
        Ok(())
    });
    let opts = options();
    app.graph(&opts).await.unwrap();
    assert_eq!(RUNS.load(Ordering::SeqCst), 0);
    app.closed_document(&opts).await.unwrap();
    assert_eq!(RUNS.load(Ordering::SeqCst), 2);
    app.deploy(&opts).await.unwrap();
    assert_eq!(RUNS.load(Ordering::SeqCst), 4);
    for (name, size) in [("a", 3), ("b", 3), ("c", 4)] {
        assert_eq!(cloud.get(name).unwrap().size, size);
    }
    assert!(app.plan(&opts).await.unwrap().is_noop());
    assert_eq!(RUNS.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn mandatory_observation_overlaps_a_build_and_is_fresh_each_plan() {
    let (cloud, state) = setup();
    cloud.0.lock().unwrap().observation = spelter::Observation::Always;
    app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Site").name("site").size(1));
        Ok(())
    })
    .deploy(&options())
    .await
    .unwrap();
    let service = cloud.clone();
    let build = spelter::Output::compute(move || {
        let service = service.clone();
        async move {
            // Yield once so a concurrent read can complete. A sequential
            // planner would still be waiting for this build to return.
            tokio::task::yield_now().await;
            assert_eq!(service.0.lock().unwrap().observations, ["site"]);
            Ok(2_u32)
        }
    });
    let revised = app(&cloud, &state, move |cx| {
        let build = build.clone();
        async move {
            cx.add(Widget::new("Site").name("site").size(build));
            Ok(())
        }
    });

    cloud.0.lock().unwrap().observations.clear();
    let plan = revised.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Site").unwrap().action, Action::Update);
    assert_eq!(cloud.0.lock().unwrap().observations, ["site"]);
    cloud.0.lock().unwrap().observations.clear();
    cloud.insert_foreign("site");
    let err = revised.plan(&options()).await.unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains("Site: something else holds its object now")
            && message.contains("Give it back to Site")
            && message.contains("cargo spelter state delete Site"),
        "{message}"
    );
    assert_eq!(cloud.get("site").unwrap().label, "made by hand");
}

#[tokio::test]
async fn first_deploy_creates_and_returns_outputs() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let widget = cx.add(Widget::new("Main").size(3u32));
        Ok(outputs! { name: widget.name, size: widget.size })
    });

    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.count(Action::Create), 1);
    assert!(
        cloud.names().is_empty(),
        "planning must not touch the cloud"
    );

    let deployment = app.deploy(&options()).await.unwrap();
    let name: String = deployment.output("name").unwrap();
    assert!(
        name.starts_with("test-Main-unit-"),
        "unexpected physical name {name}"
    );
    assert_eq!(deployment.output::<u32>("size").unwrap(), 3);
    assert_eq!(cloud.get(&name).unwrap().size, 3);
    assert_eq!(deployment.action("Main"), Some(Action::Create));
}

#[tokio::test]
async fn second_deploy_with_no_changes_calls_no_provider() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Main").size(3u32));
        Ok(())
    });
    app.deploy(&options()).await.unwrap();
    cloud.clear_log();

    assert!(app.plan(&options()).await.unwrap().is_noop());
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(deployment.action("Main"), Some(Action::Noop));
    assert!(
        cloud.log().is_empty(),
        "unexpected calls: {:?}",
        cloud.log()
    );
}

#[tokio::test]
async fn an_output_passed_as_a_prop_orders_the_deploy_and_carries_the_value() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let first = cx.scope("later").add(Widget::new("First").size(7u32));
        let second = cx.add(
            Widget::new("Second")
                .label(interpolate!("next to {}", first.name))
                .size(first.size.map(|size| size + 1)),
        );
        Ok(outputs! { second: second.name })
    });

    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["create later/First", "create Second"]);
    let second: String = deployment.output("second").unwrap();
    let stored = cloud.get(&second).unwrap();
    assert_eq!(stored.size, 8);
    assert!(
        stored.label.starts_with("next to test-later-First-unit-"),
        "{}",
        stored.label
    );
}

#[tokio::test]
async fn the_program_is_a_document_before_it_is_anything_else() {
    spelter::secret! {
        ApiToken = "SPELTER_TEST_API_TOKEN";
    }
    let (cloud, state) = setup();
    let app = common::keyed(&cloud, &state).program(|cx| async move {
        let first = cx.add(Widget::new("First").size(7u32).region("eu"));
        let second = cx.add(
            Widget::new("Second")
                .label(interpolate!("next to {}", first.name))
                .size(first.size.map(|size| size + 1))
                .token(ApiToken)
                .retain(),
        );
        Ok(outputs! { second: second.name, held: Secret::new("x".to_string()) })
    });
    // Plain data, the same whatever language wrote the program. Nothing
    // was read from the environment and no function was called to make it.
    assert_eq!(
        app.document(&options()).await.unwrap().write(),
        json!({
            "spelter": 1,
            "stack": "test",
            "stage": "unit",
            "resources": [
                { "id": "First", "type": "Test.Widget", "props": { "region": "eu", "size": 7 } },
                { "id": "Second", "type": "Test.Widget", "retain": true, "props": {
                    "label": { "$concat": ["next to ", { "$ref": ["First", "name"] }] },
                    "size": { "$call": { "closure": 0, "args": [{ "$ref": ["First", "size"] }] } },
                    "token": { "$secret": "SPELTER_TEST_API_TOKEN" },
                } },
            ],
            "outputs": {
                "held": { "$secret": { "held": 0 } },
                "second": { "$ref": ["Second", "name"] },
            },
        })
    );
}

#[tokio::test]
async fn a_changed_prop_updates_in_place() {
    let (cloud, state) = setup();
    let size = Arc::new(AtomicU32::new(1));
    let program_size = size.clone();
    let app = app(&cloud, &state, move |cx| {
        let size = program_size.load(Ordering::SeqCst);
        async move {
            let widget = cx.add(Widget::new("Main").size(size));
            Ok(outputs! { name: widget.name })
        }
    });
    let before: String = app
        .deploy(&options())
        .await
        .unwrap()
        .output("name")
        .unwrap();

    size.store(5, Ordering::SeqCst);
    let plan = app.plan(&options()).await.unwrap();
    let change = plan.change("Main").unwrap();
    assert_eq!(change.action, Action::Update);
    assert_eq!(change.props.len(), 1);
    assert_eq!(change.props[0].path, "size");

    let deployment = app.deploy(&options()).await.unwrap();
    let after: String = deployment.output("name").unwrap();
    assert_eq!(before, after, "an update keeps the physical name");
    assert_eq!(cloud.get(&after).unwrap().size, 5);
    assert_eq!(cloud.log(), ["create Main", "update Main"]);
}

#[tokio::test]
async fn an_immutable_prop_replaces_and_dependents_move_before_the_old_one_is_deleted() {
    let (cloud, state) = setup();
    let region = Arc::new(std::sync::Mutex::new("eu".to_string()));
    let program_region = region.clone();
    let app = app(&cloud, &state, move |cx| {
        let region = program_region.lock().unwrap().clone();
        async move {
            let base = cx.add(Widget::new("Base").region(region));
            let user = cx.add(Widget::new("User").label(&base.name));
            Ok(outputs! { base: base.name, user: user.name })
        }
    });
    let first = app.deploy(&options()).await.unwrap();
    let old_base: String = first.output("base").unwrap();
    cloud.clear_log();

    // The provider foresees the replacement's name, so the plan knows that
    // User's label changes, and to what, before anything exists.
    *region.lock().unwrap() = "us".to_string();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Base").unwrap().action, Action::Replace);
    let user = plan.change("User").unwrap();
    assert_eq!((user.action, user.conditional), (Action::Update, false));
    assert_eq!(user.props[0].before, Some(json!(old_base)));

    let second = app.deploy(&options()).await.unwrap();
    let new_base: String = second.output("base").unwrap();
    let user: String = second.output("user").unwrap();
    assert_ne!(old_base, new_base, "a replacement gets a new physical name");
    assert_eq!(cloud.log(), ["create Base", "update User", "delete Base"]);
    assert!(cloud.get(&old_base).is_none());
    assert_eq!(cloud.get(&new_base).unwrap().region, "us");
    assert_eq!(cloud.get(&user).unwrap().label, new_base);

    let rows = app.resources(&options()).await.unwrap();
    assert!(
        rows.iter()
            .all(|row| row.retired().is_empty() && row.status() == Status::Live)
    );
}

#[tokio::test]
async fn resources_removed_from_the_program_are_deleted_dependents_first() {
    let (cloud, state) = setup();
    let keep = Arc::new(AtomicBool::new(true));
    let program_keep = keep.clone();
    let app = app(&cloud, &state, move |cx| {
        let keep = program_keep.load(Ordering::SeqCst);
        async move {
            cx.add(Widget::new("Stays"));
            if keep {
                let base = cx.add(Widget::new("Base"));
                let middle = cx.add(Widget::new("Middle").label(&base.name));
                cx.add(Widget::new("Top").label(&middle.name));
            }
            Ok(())
        }
    });
    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 4);
    cloud.clear_log();

    keep.store(false, Ordering::SeqCst);
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.count(Action::Delete), 3);
    assert_eq!(plan.change("Stays").unwrap().action, Action::Noop);

    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["delete Top", "delete Middle", "delete Base"]);
    assert_eq!(cloud.names().len(), 1);
}

#[tokio::test]
async fn destroy_deletes_everything_and_clears_state() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let base = cx.add(Widget::new("Base"));
        cx.add(Widget::new("User").label(&base.name));
        Ok(outputs! { base: base.name })
    });
    app.deploy(&options()).await.unwrap();
    assert!(app.outputs(&options()).await.unwrap().is_some());
    cloud.clear_log();

    let plan = app.plan_destroy(&options()).await.unwrap();
    assert_eq!(plan.count(Action::Delete), 2);
    app.destroy(&options()).await.unwrap();

    assert_eq!(cloud.log(), ["delete User", "delete Base"]);
    assert!(cloud.names().is_empty());
    assert!(app.resources(&options()).await.unwrap().is_empty());
    assert!(app.outputs(&options()).await.unwrap().is_none());
    assert!(app.stages().await.unwrap().is_empty());
}

#[tokio::test]
async fn stages_are_isolated() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let widget = cx.add(Widget::new("Main").label(cx.stage()));
        Ok(outputs! { name: widget.name })
    });
    let dev: String = app
        .deploy(&Options::stage("dev"))
        .await
        .unwrap()
        .output("name")
        .unwrap();
    let prod: String = app
        .deploy(&Options::stage("prod"))
        .await
        .unwrap()
        .output("name")
        .unwrap();
    assert_ne!(dev, prod);
    assert_eq!(cloud.get(&prod).unwrap().label, "prod");

    app.destroy(&Options::stage("dev")).await.unwrap();
    assert!(cloud.get(&dev).is_none());
    assert!(
        cloud.get(&prod).is_some(),
        "destroying dev must not touch prod"
    );
    assert_eq!(app.stages().await.unwrap(), ["prod"]);
}

#[tokio::test]
async fn a_failure_skips_dependents_keeps_the_rest_and_the_next_deploy_resumes() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let broken = cx.add(Widget::new("Broken"));
        cx.add(Widget::new("Dependent").label(&broken.name));
        cx.add(Widget::new("Independent"));
        Ok(())
    });
    cloud.fail(&["Broken"]);

    let error = app.deploy(&options()).await.unwrap_err().to_string();
    assert_eq!(error, "Broken: the pretend cloud refused Broken");
    assert_eq!(cloud.log(), ["create Independent"]);

    let rows = app.resources(&options()).await.unwrap();
    let broken = rows.iter().find(|row| row.id() == "Broken").unwrap();
    assert_eq!(broken.status(), Status::Pending(Step::Create));
    assert!(rows.iter().all(|row| row.id() != "Dependent"));
    let instance = broken.current().instance().to_owned();

    cloud.fail(&[]);
    cloud.clear_log();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Broken").unwrap().action, Action::Create);
    assert_eq!(plan.change("Independent").unwrap().action, Action::Noop);

    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["create Broken", "create Dependent"]);
    let rows = app.resources(&options()).await.unwrap();
    let broken = rows.iter().find(|row| row.id() == "Broken").unwrap();
    assert_eq!(broken.status(), Status::Live);
    assert_eq!(
        broken.current().instance(),
        instance,
        "the retry reuses the instance, so the name is the same"
    );
}

#[tokio::test]
async fn retained_resources_are_forgotten_but_stay_in_the_cloud() {
    let (cloud, state) = setup();
    let declared = Arc::new(AtomicBool::new(true));
    let program_declared = declared.clone();
    let app = app(&cloud, &state, move |cx| {
        let declared = program_declared.load(Ordering::SeqCst);
        async move {
            if declared {
                cx.add(Widget::new("Precious").retain());
            }
            Ok(())
        }
    });
    app.deploy(&options()).await.unwrap();
    cloud.clear_log();

    declared.store(false, Ordering::SeqCst);
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Precious").unwrap().action, Action::Forget);
    let deployment = app.deploy(&options()).await.unwrap();

    assert_eq!(deployment.action("Precious"), Some(Action::Forget));
    assert!(cloud.log().is_empty());
    assert_eq!(cloud.names().len(), 1);
    assert!(app.resources(&options()).await.unwrap().is_empty());
}

#[tokio::test]
async fn declaring_the_same_resource_twice_registers_it_once() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let shared = || Widget::new("Shared").size(2u32);
        let first = cx.add(shared());
        let second = cx.add(shared());
        Ok(outputs! { first: first.name, second: second.name })
    });
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 1);
    assert_eq!(
        deployment.output::<String>("first").unwrap(),
        deployment.output::<String>("second").unwrap()
    );
}

#[tokio::test]
async fn mistakes_in_a_program_are_all_reported_before_anything_is_planned() {
    let (cloud, state) = setup();
    let clash = line!() + 2;
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Clash").size(1u32));
        cx.add(Widget::new("Clash").size(2u32));
        cx.add(Widget::new("not a name"));
        cx.add(Widget::new("a/b"));
        cx.add(Widget::new("Label").label(interpolate!("{} and {}", "one")));
        Ok(())
    });
    let error = app.plan(&options()).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Invalid);
    assert_eq!(
        error.to_string().lines().collect::<Vec<_>>(),
        [
            format!(
                "Test.Widget \"Clash\" is declared twice with different props, at {file}:{clash}:12 and {file}:{}:12",
                clash + 1,
                file = file!()
            )
            .as_str(),
            "Test.Widget \"not a name\": the ID \"not a name\" may only contain letters, digits, '-', '_' and '.', with '/' between parts",
            "Test.Widget \"a/b\": an ID may not contain '/'; use `Scope::scope` for a namespace",
            "interpolate!(\"{} and {}\") has 2 placeholder(s) but 1 argument(s)",
        ]
    );
    assert!(cloud.names().is_empty());
}

#[tokio::test]
async fn namespaces_keep_equal_ids_apart() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.scope("billing").add(Widget::new("Store"));
        cx.scope("search").add(Widget::new("Store"));
        Ok(())
    });
    app.deploy(&options()).await.unwrap();
    let mut rows: Vec<String> = app
        .resources(&options())
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.id().to_owned())
        .collect();
    rows.sort();
    assert_eq!(rows, ["billing/Store", "search/Store"]);
    assert_eq!(cloud.names().len(), 2);
}

#[tokio::test]
async fn an_existing_foreign_resource_is_refused_while_planning_unless_adopted() {
    let (cloud, state) = setup();
    cloud.insert_foreign("legacy-widget");
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Legacy").name("legacy-widget").size(9u32));
        Ok(())
    });

    let error = app.plan(&options()).await.unwrap_err().to_string();
    assert!(error.contains("--adopt"), "{error}");
    assert!(app.deploy(&options()).await.is_err());
    assert_eq!(
        cloud.get("legacy-widget").unwrap().size,
        1,
        "a refused resource is untouched"
    );
    assert!(app.resources(&options()).await.unwrap().is_empty());

    let adopt = Options {
        adopt: true,
        ..options()
    };
    assert_eq!(
        app.plan(&adopt).await.unwrap().to_string(),
        "Plan: 1 to adopt\n\n+ Legacy (Test.Widget) exists already\n    target \"legacy-widget\"\n    + name: \"legacy-widget\"\n    + size: 9\n    provider permissions unreported\n"
    );
    app.deploy(&adopt).await.unwrap();
    let adopted = cloud.get("legacy-widget").unwrap();
    assert_eq!(adopted.size, 9);
    let row = app.resources(&adopt).await.unwrap().pop().unwrap();
    assert_eq!(adopted.owner, Some(row.current().instance().to_owned()));
}

spelter::secret! {
    /// A token read from the environment of whoever deploys.
    WidgetToken = "SPELTER_TEST_WIDGET_TOKEN";
}

#[tokio::test]
async fn a_secret_reaches_the_provider_but_never_the_plan_or_the_state() {
    let (cloud, state) = setup();
    let token = Arc::new(std::sync::Mutex::new("first-token".to_string()));
    let program_token = token.clone();
    let app = common::keyed(&cloud, &state).program(move |cx| {
        let token = program_token.lock().unwrap().clone();
        async move {
            let widget = cx.add(Widget::new("Main").token(Secret::new(token.clone())));
            Ok(outputs! { name: widget.name, token: Secret::new(token) })
        }
    });
    let deployment = app.deploy(&options()).await.unwrap();
    let name: String = deployment.output("name").unwrap();
    assert_eq!(
        cloud.get(&name).unwrap().token.as_deref(),
        Some("first-token"),
        "the provider gets the value"
    );
    // An output that is a secret is read as one, and nothing else.
    let read: Secret<String> = deployment.output("token").unwrap();
    assert_eq!(read.expose(), "first-token");
    assert!(deployment.output::<String>("token").is_err());
    assert!(!format!("{deployment:?}").contains("first-token"));

    let recorded = everything_recorded(&app).await;
    assert!(
        !recorded.contains("first-token"),
        "state holds a secret: {recorded}"
    );
    assert!(recorded.contains("$sealed"), "{recorded}");

    // Unchanged, the secret is recognized from its fingerprint alone.
    cloud.clear_log();
    assert!(app.plan(&options()).await.unwrap().is_noop());
    app.deploy(&options()).await.unwrap();
    assert!(cloud.log().is_empty(), "{:?}", cloud.log());

    // Changed, it is an update that shows that it changed and not what to.
    *token.lock().unwrap() = "second-token".to_string();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 1 to update\n\n~ Main (Test.Widget)\n    target {name:?}\n    ~ token: <secret> → <secret>\n"
        )
    );
    app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.log(), ["rotate Main", "update Main"]);
    assert_eq!(
        cloud.get(&name).unwrap().token.as_deref(),
        Some("second-token")
    );
    let recorded = everything_recorded(&app).await;
    assert!(
        !recorded.contains("first-token") && !recorded.contains("second-token"),
        "state holds a secret: {recorded}"
    );
    assert_eq!(
        format!("{:?}", Secret::new("x".to_string())),
        "Secret(<redacted>)"
    );
}

#[tokio::test]
async fn reader_errors_show_only_public_guidance() {
    struct Custom;
    impl spelter::SecretSource for Custom {
        const NAME: &'static str = "SPELTER_TEST_CUSTOM_TOKEN";
        const HELP: Option<&'static str> = Some("Check the sandbox connection");
        fn read() -> Result<Secret<String>> {
            Err(spelter::Error::invalid("synthetic-secret-error-canary"))
        }
    }
    let (cloud, state) = setup();
    let app = common::keyed(&cloud, &state).program(|cx| async move {
        cx.add(Widget::new("Fine"));
        cx.add(Widget::new("Main").token(Custom));
        Ok(())
    });
    let error = app.deploy(&options()).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "could not read secret SPELTER_TEST_CUSTOM_TOKEN. Check the sandbox connection"
    );
    assert!(!format!("{error:?}").contains("synthetic-secret-error-canary"));
    assert!(cloud.names().is_empty());
}

#[tokio::test]
async fn named_secrets_resolve_before_any_provider_write() {
    const KEY: &str = "SPELTER_TEST_WIDGET_TOKEN";
    let Ok(scenario) = std::env::var("SPELTER_TEST_SECRET_CASE") else {
        for case in ["missing", "present"] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", "named_secrets_resolve_before_any_provider_write"])
                .env("SPELTER_TEST_SECRET_CASE", case)
                .env_remove(KEY);
            if case == "present" {
                child.env(KEY, "from-the-environment");
            }
            let output = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
        }
        return;
    };
    let (cloud, state) = setup();
    let app = common::keyed(&cloud, &state).program(|cx| async move {
        cx.add(Widget::new("Fine"));
        cx.add(Widget::new("Main").token(WidgetToken));
        Ok(())
    });
    if scenario == "missing" {
        let error = app.deploy(&options()).await.unwrap_err().to_string();
        assert_eq!(
            error,
            "could not read secret SPELTER_TEST_WIDGET_TOKEN. Export it or add it to .env"
        );
        assert!(cloud.names().is_empty(), "nothing was created");
        return;
    }
    app.deploy(&options()).await.unwrap();
    let tokens: Vec<Option<String>> = cloud
        .names()
        .iter()
        .map(|name| cloud.get(name).unwrap().token)
        .collect();
    assert!(tokens.contains(&Some("from-the-environment".to_string())));
    assert!(
        !everything_recorded(&app)
            .await
            .contains("from-the-environment")
    );
}

/// Where widgets go to be remembered. Other types can name it.
#[derive(Default)]
struct Archive;

impl Declare for Archive {
    type Resource = Widget;

    fn declare(self, stack: &StackInfo) -> Widget {
        Widget::new("Archive").retain_if(stack.stage == "prod")
    }
}

#[tokio::test]
async fn a_type_declares_a_resource_and_can_vary_it_by_stage() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let archive = cx.add(Archive);
        // Declaring it again, from anywhere, is the same resource.
        let again = cx.scope("elsewhere").root().add(Archive);
        Ok(outputs! { name: archive.name, again: again.name })
    });
    for stage in ["unit", "prod"] {
        let options = Options::stage(stage);
        let deployment = app.deploy(&options).await.unwrap();
        assert_eq!(
            deployment.output::<String>("name").unwrap(),
            deployment.output::<String>("again").unwrap()
        );
        let rows = app.resources(&options).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].retain(), stage == "prod");
    }
}

#[tokio::test]
async fn a_provider_is_built_for_what_is_declared_unless_the_program_hands_one_over() {
    let handed = Cloud::default();
    let state = MemoryState::new();
    let program = |cx: Scope| async move {
        cx.add(Widget::new("Main"));
        Ok(())
    };

    // Nothing handed over: the stack builds a `Cloud` of its own.
    let own = Stack::new("test").state(state.clone()).program(program);
    own.deploy(&options()).await.unwrap();
    assert!(handed.names().is_empty());
    assert_eq!(own.resources(&options()).await.unwrap().len(), 1);

    let given = Stack::new("test")
        .provide(handed.clone())
        .state(MemoryState::new())
        .program(program);
    given.deploy(&options()).await.unwrap();
    assert_eq!(handed.names().len(), 1);
}

#[tokio::test]
async fn the_last_resource_of_a_type_can_still_be_deleted() {
    let (cloud, state) = setup();
    let declared = Arc::new(AtomicBool::new(true));
    let program_declared = declared.clone();
    let program = move |cx: Scope| {
        let declared = program_declared.load(Ordering::SeqCst);
        async move {
            if declared {
                cx.add(Widget::new("Main"));
            }
            Ok(())
        }
    };
    let app = app(&cloud, &state, program.clone());
    app.deploy(&options()).await.unwrap();
    declared.store(false, Ordering::SeqCst);

    // Nothing declares a widget any more. A stack that was never told
    // about the cloud cannot know how to delete one, and says what is
    // missing, down to the package the type came from.
    let unaware = Stack::new("test").state(state.clone()).program(program);
    let error = unaware.deploy(&options()).await.unwrap_err().to_string();
    assert_eq!(
        error,
        "state holds Main, a Test.Widget, and this program no longer has a provider for that type; depend on `spelter` again to change or delete it"
    );
    assert_eq!(cloud.names().len(), 1, "nothing was deleted");

    // A stack that holds the provider knows every type it manages.
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(deployment.action("Main"), Some(Action::Delete));
    assert!(cloud.names().is_empty());
}

#[tokio::test]
async fn the_plan_reads_like_the_documentation() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Main").size(3u32));
        Ok(())
    });
    let plan = app.plan(&options()).await.unwrap();
    let name = plan.change("Main").unwrap().target.as_ref().unwrap();
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 1 to create\n\n+ Main (Test.Widget)\n    target {name:?}\n    + size: 3\n    provider permissions unreported\n"
        )
    );
    app.deploy(&options()).await.unwrap();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.to_string(),
        "Plan: no changes\n\n• Main (Test.Widget)\n"
    );
}

#[tokio::test]
async fn local_state_round_trips_through_the_disk() {
    let directory = std::env::temp_dir().join(format!("spelter-sdk-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let cloud = Cloud::default();
    let app = Stack::new("test")
        .provide(cloud.clone())
        .state(LocalState::new(&directory))
        .program(|cx| async move {
            let widget = cx.scope("nested").add(Widget::new("Main").size(4u32));
            Ok(outputs! { name: widget.name })
        });
    app.deploy(&options()).await.unwrap();

    let path = directory.join("test/unit/resources/nested__Main.json");
    assert!(path.exists(), "expected a state file at {}", path.display());
    let store = LocalState::new(&directory);
    let rows = store.list("test", "unit").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id(), "nested/Main");
    assert_eq!(rows[0].origin(), Some("spelter"));
    assert!(app.plan(&options()).await.unwrap().is_noop());

    app.destroy(&options()).await.unwrap();
    assert!(store.list("test", "unit").await.unwrap().is_empty());
    assert!(!path.exists());
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Everything a stage has in state, as text: rows and outputs.
async fn everything_recorded(app: &spelter::App) -> String {
    let rows = app.resources(&options()).await.unwrap();
    let outputs = app.outputs(&options()).await.unwrap();
    format!(
        "{} {}",
        spelter::serde_json::to_string(&rows).unwrap(),
        spelter::serde_json::to_string(&outputs).unwrap()
    )
}

#[tokio::test]
async fn conflicting_retention_is_rejected_in_either_order() {
    for retain in [true, false] {
        let (cloud, state) = setup();
        let app = app(&cloud, &state, move |cx| async move {
            cx.add(Widget::new("Data").retain_if(retain));
            cx.add(Widget::new("Data").retain_if(!retain));
            Ok(())
        });
        let error = app.deploy(&options()).await.unwrap_err().to_string();
        assert!(
            error.contains("Data") && error.contains("different removal policies"),
            "{error}"
        );
        assert!(cloud.names().is_empty());
    }
}

#[tokio::test]
async fn protection_is_scoped_to_the_stage_and_survives_serialization() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Data").protect_if(cx.stage() == "prod"));
        Ok(())
    });
    let prod = Options::stage("prod");
    let doc = app.document(&prod).await.unwrap();
    let written = doc.write();
    assert_eq!(written["resources"][0]["protect"], true);
    assert_eq!(spelter::Document::read(&written).unwrap(), doc);
    app.deploy(&prod).await.unwrap();
    app.deploy(&options()).await.unwrap();
    let row = app.resources(&prod).await.unwrap().pop().unwrap();
    let stored = spelter::serde_json::to_value(row).unwrap();
    assert!(
        spelter::serde_json::from_value::<spelter::Row>(stored)
            .unwrap()
            .protect()
    );
    app.destroy(&options()).await.unwrap();
    assert!(
        app.destroy(&prod)
            .await
            .unwrap_err()
            .to_string()
            .contains("Data")
    );
    assert_eq!(cloud.names().len(), 1);
}

#[tokio::test]
async fn conflicting_protection_is_rejected() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Data").protect());
        cx.add(Widget::new("Data"));
        Ok(())
    });
    assert!(
        app.document(&options())
            .await
            .unwrap_err()
            .to_string()
            .contains("protect")
    );
}

#[tokio::test]
async fn adoption_is_explicit_for_each_resource_and_round_trips() {
    let (cloud, state) = setup();
    cloud.insert_foreign("legacy-widget");
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Legacy").name("legacy-widget").adopt());
        cx.add(Widget::new("Private").adopt_if(false));
        cx.add(Widget::new("Default"));
        Ok(())
    });
    let doc = app.document(&options()).await.unwrap();
    let mut written = doc.write();
    assert_eq!(written["resources"][0]["adopt"], true);
    assert_eq!(written["resources"][1]["adopt"], false);
    assert!(written["resources"][2].get("adopt").is_none());
    assert_eq!(spelter::Document::read(&written).unwrap(), doc);
    written["resources"][1]["adopt"] = json!("false");
    assert!(spelter::Document::read(&written).is_err());
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(deployment.action("Legacy"), Some(Action::Adopt));
}

#[tokio::test]
async fn conflicting_adoption_is_rejected() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Data").adopt_if(false));
        cx.add(Widget::new("Data"));
        Ok(())
    });
    assert!(
        app.document(&options())
            .await
            .unwrap_err()
            .to_string()
            .contains("adoption")
    );
}

#[tokio::test]
async fn rename_history_resolves_relative_and_absolute_scopes() {
    let (cloud, state) = setup();
    let before = app(&cloud, &state, |cx| async move {
        cx.scope("Legacy").add(Widget::new("Bucket"));
        Ok(())
    });
    before.deploy(&options()).await.unwrap();
    let names = cloud.names();
    let after = app(&cloud, &state, |cx| async move {
        cx.scope("Site").add(
            Widget::new("Assets")
                .renamed_from("Static")
                .renamed_from("/Legacy/Bucket"),
        );
        Ok(())
    });
    let doc = after.document(&options()).await.unwrap();
    assert_eq!(doc.resources[0].former, ["Site/Static", "Legacy/Bucket"]);
    assert_eq!(spelter::Document::read(&doc.write()).unwrap(), doc);
    after.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names(), names);
    assert!(after.plan(&options()).await.unwrap().is_noop());
}

#[tokio::test]
async fn confirmed_targets_cannot_be_overwritten_or_deleted_after_an_ownership_change() -> Result<()>
{
    for removing in [true, false] {
        let cloud = Cloud::default();
        let state = MemoryState::new();
        app(&cloud, &state, |cx| async move {
            cx.add(Widget::new("Kept").name("storage"));
            Ok(())
        })
        .deploy(&options())
        .await?;
        cloud.clear_log();
        cloud.insert_foreign("storage");
        let app = app(&cloud, &state, |cx| async move {
            cx.add(Widget::new("Kept").name("storage").size(8_u32));
            Ok(())
        });
        let before = app.resources(&options()).await?;
        let result = if removing {
            app.destroy(&options()).await
        } else {
            app.deploy(&options()).await
        };
        assert!(result.is_err(), "provider calls: {:?}", cloud.log());
        assert!(cloud.log().is_empty());
        assert_eq!(cloud.get("storage").unwrap().label, "made by hand");
        assert_eq!(app.resources(&options()).await?, before);
    }
    Ok(())
}
