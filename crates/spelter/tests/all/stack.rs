use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use common::{Cloud, Widget, app, options};
use spelter::prelude::*;
use spelter::serde_json::json;
use spelter::{Action, ErrorKind, MemoryState, Options};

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
async fn a_program_becomes_one_document_per_stage() {
    let (cloud, state) = setup();
    let app = app(&cloud, &state, |cx| async move {
        let widget = cx
            .scope("nested")
            .add(Widget::new("Main").label(cx.stage()));
        Ok(outputs! { name: widget.name })
    });
    for stage in ["dev", "prod"] {
        let opts = Options::stage(stage);
        let name: String = app.deploy(&opts).await.unwrap().output("name").unwrap();
        assert_eq!(cloud.get(&name).unwrap().label, stage);
        let row = app.resources(&opts).await.unwrap().pop().unwrap();
        assert_eq!((row.id(), row.origin()), ("nested/Main", Some("spelter")));
    }
    let dev = Options::stage("dev");
    assert_eq!(
        app.plan_destroy(&dev).await.unwrap().count(Action::Delete),
        1
    );
    app.destroy(&dev).await.unwrap();
    assert_eq!(app.stages().await.unwrap(), ["prod"]);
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

spelter::secret! {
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

    cloud.clear_log();
    assert!(app.plan(&options()).await.unwrap().is_noop());
    app.deploy(&options()).await.unwrap();
    assert!(cloud.log().is_empty(), "{:?}", cloud.log());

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
                .args([
                    "--exact",
                    "stack::named_secrets_resolve_before_any_provider_write",
                ])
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

    let unaware = Stack::new("test").state(state.clone()).program(program);
    let error = unaware.deploy(&options()).await.unwrap_err().to_string();
    assert_eq!(
        error,
        "state holds Main, a Test.Widget, and this program no longer has a provider for that type; depend on `spelter` again to change or delete it"
    );
    assert_eq!(cloud.names().len(), 1, "nothing was deleted");

    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(deployment.action("Main"), Some(Action::Delete));
    assert!(cloud.names().is_empty());
}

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
