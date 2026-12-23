use crate::common;

use common::{Cloud, Widget, app, options};
use spelter::prelude::*;
use spelter::serde_json::{json, to_value};
use spelter::{Action, AuthorizedEffect, Document, MemoryState, Receipt, SavedPlan, StateStore};

async fn apply(app: &App, plan: &SavedPlan) -> Result<(spelter::Deployment, Receipt)> {
    app.apply_saved(plan, plan.digest(), false).await
}

fn stack(cloud: &Cloud, state: &MemoryState) -> spelter::App {
    app(cloud, state, |cx| async move {
        let data = cx.add(Widget::new("Data").name("storage").size(3_u32));
        let api = cx
            .scope("Web")
            .add(Widget::new("Api").name("server").label(&data.arn));
        cx.add(Widget::new("Gateway").name("edge").label(&api.name));
        Ok(outputs! { address:api.arn, size:data.size })
    })
}

#[tokio::test]
async fn graph_retains_paths_locations_transitive_consumers_and_outputs() {
    let cloud = Cloud::default();
    let app = stack(&cloud, &MemoryState::new());
    let declared = app.graph(&options()).await.unwrap();
    assert!(cloud.log().is_empty());
    assert!(!declared.resolved);
    assert_eq!(declared.edges.len(), 2);
    let impact = declared.explain("Data", &["arn".into()]).unwrap();
    let source = impact.nodes["Data"].sources.first().unwrap();
    assert!(source.file.ends_with("approval.rs") && source.line > 0);
    assert_eq!(impact.consumers[0].inputs[0].pointer, "/props/label");
    assert_eq!(
        impact.affected.into_iter().collect::<Vec<_>>(),
        ["Gateway", "Web/Api"]
    );
    assert_eq!(impact.outputs.into_iter().collect::<Vec<_>>(), ["address"]);
    let size = declared.explain("Data", &["size".into()]).unwrap();
    assert!(size.consumers.is_empty());
    assert_eq!(size.outputs.into_iter().collect::<Vec<_>>(), ["size"]);
    assert_eq!(declared.explain("Web", &[]).unwrap().nodes.len(), 1);
    assert!(declared.explain("We", &[]).is_err());
    assert!(declared.dot().contains("\"Web/Api\" -> \"Data\""));
    let (_, saved) = app.save_plan(&options()).await.unwrap();
    let graph = saved.graph().unwrap();
    assert!(graph.resolved);
    assert_eq!(graph.nodes["Data"].target.as_deref(), Some("storage"));
    assert_eq!(graph.nodes["Data"].sources, declared.nodes["Data"].sources);
    let permissions = saved.permissions().unwrap();
    assert!(permissions.check(&declared.permissions()).is_err());
    assert!(
        permissions.check(&permissions).is_err(),
        "an unreported provider must fail closed"
    );
}

#[tokio::test]
async fn authoring_builds_are_pinned_once_and_the_app_is_not_run_on_apply() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let program = app(&cloud, &state, move |cx| {
        let calls = calls.clone();
        async move {
            let code = spelter::Output::compute(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok("a-build-result".to_string()) }
            });
            cx.add(
                Widget::new("Api")
                    .name("server")
                    .label(code.map(|s| s.to_uppercase())),
            );
            Ok(outputs! { build:code })
        }
    });
    let doc = program.document(&options()).await.unwrap();
    assert!(doc.check_closed().is_err());
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let (_, saved) = program.save_plan(&options()).await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(!to_value(&saved).unwrap().to_string().contains("$call"));
    let host = app(&cloud, &state, |_| async {
        Err::<(), _>(spelter::Error::invalid("a saved apply ran the author"))
    });
    let (_, receipt) = apply(&host, &saved).await.unwrap();
    assert_eq!(receipt.effects.len(), 1);
    assert_eq!(cloud.get("server").unwrap().label, "A-BUILD-RESULT");
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn effects_cannot_close_over_secrets_outputs_or_opaque_actions() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let capture = app(&cloud, &state, |cx| async move {
        let item = cx.add(Widget::new("First"));
        cx.add(Widget::new("Later").label(item.name.map(|name| name.to_uppercase())));
        Ok(())
    });
    assert!(capture.save_plan(&options()).await.is_err());
    let held = common::keyed(&cloud, &state).program(|cx| async move {
        cx.add(Widget::new("Held").token(Secret::new("do-not-disclose".to_string())));
        Ok(())
    });
    let Err(err) = held.save_plan(&options()).await else {
        panic!("closed over a secret")
    };
    assert!(
        err.to_string().contains("held secret") && !err.to_string().contains("do-not-disclose")
    );
    let action = app(&cloud, &state, |cx| async move {
        let _ = cx.action("Arbitrary", 42_u32, |_: u32| async { Ok(12_u32) });
        Ok(())
    });
    assert!(action.save_plan(&options()).await.is_err());
    assert!(cloud.log().is_empty());
}

#[tokio::test]
async fn resume_is_limited_to_the_unfinished_reviewed_operations() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = stack(&cloud, &state);
    let (_, plan) = app.save_plan(&options()).await.unwrap();
    let saved = SavedPlan::read(to_value(&plan).unwrap()).unwrap();
    let expected = plan.digest();
    assert_eq!(plan.effects().len(), 3);
    cloud.fail(&["Web/Api"]);
    assert!(app.apply_saved(&saved, expected, false).await.is_err());
    assert_eq!(cloud.log(), ["create Data"]);
    cloud.fail(&[]);
    let (_, receipt) = app.apply_saved(&saved, expected, false).await.unwrap();
    saved.verify_receipt(&receipt).unwrap();
    assert_eq!(receipt.previous.len(), 1);
    assert_eq!(receipt.previous[0].id, "Data");
    assert_eq!(
        receipt
            .effects
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        ["Web/Api", "Gateway"]
    );
    let (_, again) = app.apply_saved(&saved, expected, false).await.unwrap();
    assert!(again.effects.is_empty() && again.requested.is_empty());
    assert_eq!(again.previous.len(), 3);
    assert_eq!(
        cloud.log(),
        ["create Data", "create Web/Api", "create Gateway"]
    );
    let (_, destroy) = app
        .review_document(Document::empty("test", "unit"), &options())
        .await
        .unwrap();
    assert_eq!(destroy.effects().len(), 3);
    let (_, deleted) = apply(&app, &destroy).await.unwrap();
    assert_eq!(
        deleted
            .effects
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        ["Gateway", "Web/Api", "Data"]
    );
    assert!(cloud.names().is_empty());
    let (_, again) = apply(&app, &destroy).await.unwrap();
    assert!(again.effects.is_empty());
}

#[tokio::test]
async fn stale_targets_backends_state_and_late_conflicts_stop_before_writes() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = stack(&cloud, &state);
    let (_, saved) = app.save_plan(&options()).await.unwrap();
    let digest = saved.digest();
    assert!(app.apply_saved(&saved, "mismatched", false).await.is_err());
    let other = stack(&cloud, &MemoryState::new());
    assert!(other.apply_saved(&saved, digest, false).await.is_err());
    cloud.0.lock().unwrap().destination = Some("elsewhere".into());
    assert!(app.apply_saved(&saved, digest, false).await.is_err());
    cloud.0.lock().unwrap().destination = None;
    cloud.insert_foreign("edge");
    assert!(app.apply_saved(&saved, digest, false).await.is_err());
    assert!(cloud.log().is_empty());
    assert!(app.resources(&options()).await.unwrap().is_empty());
    cloud.0.lock().unwrap().widgets.clear();
    app.apply_saved(&saved, digest, false).await.unwrap();
    cloud.clear_log();
    let row = app.resources(&options()).await.unwrap().remove(0);
    let changed = spelter_core::step(
        Some(&row),
        spelter_core::Transition::Record {
            recorded: row.recorded(),
            inputs: row.current().inputs().clone(),
            upstream: row.current().upstream().to_vec(),
            on_removal: row.on_removal(),
            protect: true,
        },
    )
    .unwrap()
    .unwrap();
    let row = spelter_core::step(
        Some(&changed),
        spelter_core::Transition::Checkpoint {
            approval: row.approval().map(str::to_owned),
        },
    )
    .unwrap()
    .unwrap();
    state
        .lock("test", "unit")
        .await
        .unwrap()
        .put(&row)
        .await
        .unwrap();
    assert!(app.apply_saved(&saved, digest, false).await.is_err());
    assert!(cloud.log().is_empty());
}

fn changed_operations(original: &AuthorizedEffect) -> Vec<AuthorizedEffect> {
    let mut variants = Vec::new();
    macro_rules! alter {
        ($($field:ident).+ = $value:expr) => {{
            let mut effect=original.clone();
            effect.$($field).+ = $value;
            variants.push(effect);
        }};
    }
    alter!(stack = "another".into());
    alter!(stage = "prod".into());
    alter!(id = "Gateway".into());
    alter!(kind = "Other.Kind".into());
    alter!(action = Action::Delete);
    alter!(provider.local = true);
    alter!(provider.name = Some("east".into()));
    alter!(version = 2);
    alter!(destination = Some("elsewhere".into()));
    alter!(target = "other".into());
    alter!(instance = "replaced".into());
    alter!(inputs = "changed".into());
    alter!(permissions = "expanded".into());
    alter!(delete_first = true);
    variants
}

#[tokio::test]
async fn checking_receipts_rejects_substitutions_duplicates_and_non_preflighted_work() {
    let app = stack(&Cloud::default(), &MemoryState::new());
    let (_, saved) = app.save_plan(&options()).await.unwrap();
    let mut changed = to_value(&saved).unwrap();
    changed["review"]["steps"]["Data"]["step"]["inputs"]["props"]["size"] = json!(42);
    assert!(SavedPlan::read(changed).is_err());
    let authorized = saved.effects();
    let mut r = Receipt {
        approval: saved.digest().into(),
        previous: Vec::new(),
        requested: authorized.clone(),
        effects: vec![],
    };
    assert!(saved.verify_receipt(&r).is_err(), "empty confirmation");
    r.effects = authorized.iter().rev().cloned().collect();
    saved.verify_receipt(&r).unwrap();
    for variant in changed_operations(&authorized[0]) {
        r.effects = vec![variant.clone()];
        assert!(saved.verify_receipt(&r).is_err(), "{variant:?}");
        r.requested = r.effects.clone();
        assert!(saved.verify_receipt(&r).is_err(), "{variant:?}");
        r.requested = authorized.clone();
    }
    r.effects = vec![authorized[0].clone(); 2];
    assert!(saved.verify_receipt(&r).is_err());
    r.effects.pop();
    r.requested.remove(0);
    assert!(saved.verify_receipt(&r).is_err());
    r.effects.clear();
    r.approval = "changed".to_string();
    assert!(saved.verify_receipt(&r).is_err());
}

#[tokio::test]
#[ignore = "scripts/check proof runs the real Lean toolchain"]
async fn lean_and_rust_agree_on_all_committed_fields_and_composition() {
    let app = stack(&Cloud::default(), &MemoryState::new());
    let (_, saved) = app.save_plan(&options()).await.unwrap();
    let (_, mut receipt) = app.apply_saved(&saved, saved.digest(), true).await.unwrap();
    saved.prove_receipt(&receipt).unwrap();
    let allowed = saved.effects();
    saved.prove(&allowed[1..]).unwrap();
    saved.prove(&[]).unwrap();
    assert!(
        saved
            .prove(&[allowed[0].clone(), allowed[0].clone()])
            .is_err()
    );
    for operation in changed_operations(&allowed[0]) {
        let Err(error) = saved.prove(&[operation]) else {
            panic!("Lean accepted an unauthorized effect")
        };
        assert!(error.to_string().contains("refused"), "{error}");
    }
    let mut repeated = receipt.clone();
    repeated.previous.push(allowed[0].clone());
    assert!(saved.verify_receipt(&repeated).is_err());
    assert!(saved.prove_receipt(&repeated).is_err());
    let mut resumed = receipt.clone();
    resumed.previous.push(resumed.requested.remove(0));
    resumed.effects.retain(|e| !resumed.previous.contains(e));
    saved.verify_receipt(&resumed).unwrap();
    saved.prove_receipt(&resumed).unwrap();
    let mut omitted = receipt.clone();
    omitted.effects.pop();
    assert!(saved.prove_receipt(&omitted).is_err());
    receipt.requested.remove(0);
    assert!(saved.prove_receipt(&receipt).is_err());
    receipt.approval.push('X');
    assert!(saved.prove_receipt(&receipt).is_err());
}

#[tokio::test]
async fn a_rotated_or_missing_secret_stops_the_whole_apply_and_never_appears_in_evidence() {
    const TEST: &str =
        "approval::a_rotated_or_missing_secret_stops_the_whole_apply_and_never_appears_in_evidence";
    const KEY: &str = "SPELTER_APPROVAL_CANARY";
    const CANARY: &str = "not-serializable-9aca39e9";
    struct Token;
    impl spelter::SecretSource for Token {
        const NAME: &'static str = KEY;
        fn read() -> Result<Secret<String>> {
            Ok(Secret::new(CANARY.to_string()))
        }
    }
    let Ok(case) = std::env::var("SPELTER_TEST_APPROVAL_CASE") else {
        for case in ["matching", "rotated", "missing"] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST])
                .env("SPELTER_TEST_APPROVAL_CASE", case)
                .env_remove(KEY);
            if case != "missing" {
                command.env(
                    KEY,
                    if case == "matching" {
                        CANARY
                    } else {
                        "different-value"
                    },
                );
            }
            let result = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "{case} {stdout}"
            );
        }
        return;
    };
    let cloud = Cloud::default();
    let app = common::keyed(&cloud, &MemoryState::new()).program(|cx| async move {
        cx.add(Widget::new("First"));
        cx.add(Widget::new("Second").name("private").token(Token));
        Ok(())
    });
    let (_, saved) = app.save_plan(&options()).await.unwrap();
    let permission = &saved.permissions().unwrap().resources["Second"].access;
    let route = permission.secrets.first().unwrap();
    assert_eq!(route.name, KEY);
    assert_eq!(route.pointer, "/props/token");
    assert!(
        !to_value(permission)
            .unwrap()
            .to_string()
            .contains("$sealed")
    );
    let report = to_value(&saved).unwrap().to_string();
    assert!(report.contains(KEY) && report.contains("$sealed") && !report.contains(CANARY));
    let attempt = apply(&app, &saved).await;
    if case == "matching" {
        let (_, receipt) = attempt.unwrap();
        assert_eq!(cloud.get("private").unwrap().token.as_deref(), Some(CANARY));
        assert!(!to_value(&receipt).unwrap().to_string().contains(CANARY));
        assert!(
            !to_value(app.resources(&options()).await.unwrap())
                .unwrap()
                .to_string()
                .contains(CANARY)
        );
        let (_, retry) = apply(&app, &saved).await.unwrap();
        assert!(retry.effects.is_empty());
    } else {
        let Err(error) = attempt else {
            panic!("applied with a different secret")
        };
        assert!(
            !error.to_string().contains(CANARY) && !error.to_string().contains("different-value")
        );
        assert!(cloud.names().is_empty());
    }
}

#[tokio::test]
async fn implicit_access_changed_by_the_provider_is_not_a_noop() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let program = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Site").name("editor"));
        Ok(())
    });
    let readonly = json!({"operations":["get"],"unchanged":"a".repeat(512)});
    let writer = json!({"operations":["get","set"],"unchanged":"a".repeat(512)});
    cloud.0.lock().unwrap().access = Some(readonly.clone());
    let (_, create) = program.save_plan(&options()).await.unwrap();
    let policy = create.permissions().unwrap();
    apply(&program, &create).await.unwrap();
    let (_, first) = program.save_plan(&options()).await.unwrap();
    cloud.clear_log();

    cloud.0.lock().unwrap().access = Some(writer.clone());
    let (plan, expanded) = program.save_plan(&options()).await.unwrap();
    let site = plan.change("Site").unwrap();
    assert_eq!(site.action, Action::Update);
    assert!(site.props.is_empty() && site.grants.is_empty());
    let access = site.access.as_ref().unwrap();
    assert!(access.requires_review && !access.unresolved);
    assert_eq!(access.before.as_ref().unwrap().additional, Some(readonly));
    assert_eq!(access.after.as_ref().unwrap().additional, Some(writer));
    assert!(
        plan.to_string()
            .contains(r#"+ provider access.operations[1]  "set""#)
    );
    assert!(!plan.to_string().contains("unchanged"));
    assert!(expanded.permissions().unwrap().check(&policy).is_err());
    assert!(apply(&program, &first).await.is_err());
    assert!(cloud.log().is_empty());

    apply(&program, &expanded).await.unwrap();
    assert_eq!(cloud.log().len(), 1);
    assert!(program.plan(&options()).await.unwrap().is_noop());
}

#[tokio::test]
async fn read_only_targets_are_pinned_without_claiming_ownership() {
    let cloud = Cloud::default();
    cloud.insert_foreign("shared");
    let state = MemoryState::new();
    let app = app(&cloud, &state, |cx| async move {
        let data = cx.lookup(Widget::new("Shared").name("shared"));
        let second = cx.lookup(Widget::new("OtherReader").name("shared"));
        cx.add(
            Widget::new("Client")
                .name("consumer")
                .size(&data.size)
                .label(&second.name),
        );
        Ok(())
    });
    let (_, saved) = app.save_plan(&options()).await.unwrap();
    assert_eq!(
        saved.graph().unwrap().nodes["Shared"].target.as_deref(),
        Some("shared")
    );
    assert_eq!(saved.effects().len(), 1);
    assert!(saved.permissions().unwrap().resources["Shared"].lookup);
    let resize = |n| {
        cloud
            .0
            .lock()
            .unwrap()
            .widgets
            .get_mut("shared")
            .unwrap()
            .size = n
    };
    resize(3);
    assert!(apply(&app, &saved).await.is_err());
    assert!(cloud.log().is_empty());
    assert!(app.resources(&options()).await.unwrap().is_empty());
    resize(1);
    let (_, receipt) = apply(&app, &saved).await.unwrap();
    assert_eq!(receipt.effects.len(), 1);
    assert_eq!(receipt.effects[0].id, "Client");
    let (_, again) = apply(&app, &saved).await.unwrap();
    assert!(again.effects.is_empty());
    app.destroy(&options()).await.unwrap();
    assert_eq!(cloud.names(), ["shared"]);
}

#[tokio::test]
async fn a_retry_after_its_outputs_landed_stops_when_a_lookup_changed() {
    let cloud = Cloud::default();
    cloud.insert_foreign("shared");
    let state = MemoryState::new();
    let app = app(&cloud, &state, |cx| async move {
        let data = cx.lookup(Widget::new("Shared").name("shared"));
        Ok(outputs! { size: data.size })
    });
    let (_, saved) = app.save_plan(&options()).await.unwrap();
    apply(&app, &saved).await.unwrap();
    let landed = app.export_state(&options()).await.unwrap();
    assert!(landed.outputs.is_some());
    cloud
        .0
        .lock()
        .unwrap()
        .widgets
        .get_mut("shared")
        .unwrap()
        .size = 5;
    let error = apply(&app, &saved).await.unwrap_err().to_string();
    assert!(
        error.contains("the stack outputs changed since review. Plan again"),
        "{error}"
    );
    assert_eq!(app.export_state(&options()).await.unwrap(), landed);
    assert!(cloud.log().is_empty());
}

#[tokio::test]
async fn an_import_change_blocks_even_unrelated_writes_before_the_first_call() {
    let state = MemoryState::new();
    let cloud = Cloud::default();
    let publish = |size| {
        Stack::new("source")
            .state(state.clone())
            .program(move |_| async move { Ok(outputs! { capacity: size }) })
    };
    publish(3_u32).deploy(&options()).await.unwrap();
    let consumer = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("First"));
        let source = StackRef::new("source", "unit");
        cx.add(Widget::new("Client").size(source.output::<u32>("capacity")));
        Ok(())
    });
    let (_, saved) = consumer.save_plan(&options()).await.unwrap();
    let access = saved.permissions().unwrap();
    let origin = access.resources["Client"].imports.first().unwrap();
    assert_eq!(origin.pointer, "/props/size");
    assert_eq!(origin.reference.stack, "source");
    publish(4_u32).deploy(&options()).await.unwrap();
    assert!(apply(&consumer, &saved).await.is_err());
    assert!(cloud.log().is_empty());
    publish(3_u32).deploy(&options()).await.unwrap();
    let (_, receipt) = apply(&consumer, &saved).await.unwrap();
    assert_eq!(receipt.effects.len(), 2);
}

#[tokio::test]
async fn renames_survive_a_failed_apply_without_changing_physical_names() {
    let state = MemoryState::new();
    let cloud = Cloud::default();
    let base = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Original"));
        Ok(())
    });
    base.deploy(&options()).await.unwrap();
    let names = cloud.names();
    cloud.clear_log();
    let renamed = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Current").renamed_from("Original").size(8_u32));
        Ok(())
    });
    let (_, saved) = renamed.save_plan(&options()).await.unwrap();
    assert_eq!(saved.changes()[0].renamed_from.as_deref(), Some("Original"));
    assert_eq!(saved.effects()[0].target, names[0]);
    assert!(cloud.log().is_empty());
    cloud.fail(&["Current"]);
    assert!(apply(&renamed, &saved).await.is_err());
    cloud.fail(&[]);
    let (_, receipt) = apply(&renamed, &saved).await.unwrap();
    assert_eq!(receipt.effects.len(), 1);
    assert_eq!(cloud.names(), names);
    assert_eq!(cloud.get(&names[0]).unwrap().size, 8);
    let (_, retry) = apply(&renamed, &saved).await.unwrap();
    assert!(retry.effects.is_empty());
}

#[tokio::test]
async fn losing_ownership_of_an_update_or_deletion_blocks_the_entire_preflight() {
    for removing in [false, true] {
        let cloud = Cloud::default();
        let state = MemoryState::new();
        app(&cloud, &state, |cx| async move {
            cx.add(Widget::new("Kept").name("existing"));
            Ok(())
        })
        .deploy(&options())
        .await
        .unwrap();
        cloud.clear_log();
        let app = app(&cloud, &state, move |cx| async move {
            cx.add(Widget::new("First").name("other"));
            if !removing {
                cx.add(Widget::new("Kept").name("existing").size(8_u32));
            }
            Ok(())
        });
        let (_, saved) = app.save_plan(&options()).await.unwrap();
        let before = app.resources(&options()).await.unwrap();
        cloud.insert_foreign("existing");
        assert!(apply(&app, &saved).await.is_err(), "removing={removing}");
        assert!(
            cloud.log().is_empty(),
            "a call ran before checking the other target"
        );
        assert_eq!(app.resources(&options()).await.unwrap(), before);
        assert!(app.save_plan(&options()).await.is_err());
    }
}

#[tokio::test]
async fn changing_secret_sources_is_an_access_change_even_when_the_values_match() -> Result<()> {
    struct Reader;
    struct Writer;
    impl spelter::SecretSource for Reader {
        const NAME: &'static str = "READER";
        fn read() -> Result<Secret<String>> {
            Ok(Secret::new("same-test-material".into()))
        }
    }
    impl spelter::SecretSource for Writer {
        const NAME: &'static str = "WRITER";
        fn read() -> Result<Secret<String>> {
            Reader::read()
        }
    }
    let cloud = Cloud::default();
    cloud.0.lock().unwrap().access = Some(json!({}));
    let state = MemoryState::new();
    let service = |writer: bool, export: bool| {
        common::keyed(&cloud, &state).program(move |cx| async move {
            let api = Widget::new("Api").name("fixed");
            cx.add(if writer {
                api.token(Writer)
            } else {
                api.token(Reader)
            });
            let mut out = Outputs::new();
            if export {
                out = out.with("credential", &spelter::Input::named::<Reader>());
            }
            Ok(out)
        })
    };
    let base = service(false, false);
    let declared = base.graph(&options()).await?;
    let route = declared.nodes["Api"].access.secrets.first().unwrap();
    assert_eq!((&*route.name, &*route.pointer), ("READER", "/props/token"));
    base.deploy(&options()).await?;
    let (unchanged, saved) = base.save_plan(&options()).await?;
    assert!(unchanged.is_noop());
    let allowed = saved.permissions()?;
    allowed.check(&allowed)?;
    let (changes, switched) = service(true, false).save_plan(&options()).await?;
    let change = changes.change("Api").unwrap();
    assert_eq!(change.action, Action::Update);
    assert!(change.access.as_ref().unwrap().requires_review);
    let text = changes.to_string();
    assert!(text.contains("- secret \"READER\" → /props/token"));
    assert!(text.contains("+ secret \"WRITER\" → /props/token"));
    let refusal = switched.permissions()?.check(&allowed).unwrap_err();
    assert!(refusal.to_string().contains("WRITER"));
    let (_, exported) = service(false, true).save_plan(&options()).await?;
    let access = exported.permissions()?;
    assert_eq!(
        access.secret_outputs.first().unwrap().pointer,
        "/credential"
    );
    assert!(access.check(&allowed).is_err());
    let report = to_value(exported.graph()?)?.to_string();
    assert!(!report.contains("same-test-material") && !report.contains("$sealed"));
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/check proof runs the real Lean toolchain"]
async fn lean_and_rust_agree_on_runtime_policy_routes_and_permission_expansions() -> Result<()> {
    use spelter::{ImportUse, Permissions, SecretUse};
    let cloud = Cloud::default();
    cloud.0.lock().unwrap().access = Some(json!({"logging": true, "scope":"test"}));
    let (_, plan) = stack(&cloud, &MemoryState::new())
        .save_plan(&options())
        .await?;
    let mut allowed = plan.permissions()?;
    let token = SecretUse {
        name: "TOKEN".into(),
        pointer: "/given/api/wiring".into(),
    };
    let imported: ImportUse = spelter::serde_json::from_value(json!({
        "reference":{"stack":"public", "stage":"demo", "source":{"output":"size"}},
        "pointer":"/props/size"
    }))?;
    let entry = allowed.resources.get_mut("Web/Api").unwrap();
    entry
        .access
        .bindings
        .insert("threshold".into(), json!({"minimum": 0.0}));
    entry.imports.insert(imported.clone());
    entry.access.secrets.insert(token.clone());
    entry
        .access
        .bindings
        .insert("nested.store".into(), json!([{"action":"read"}]));
    let check = |case: &str, p: &Permissions, yes: bool| {
        let verdict = p.compare(&allowed);
        assert_eq!(verdict.authorized(), yes, "verdict {case}: {verdict:?}");
        assert_eq!(to_value(&verdict).unwrap()["authorized"], yes);
        assert_eq!(p.check(&allowed).is_ok(), yes, "Rust {case}");
        let result = p.prove(&allowed);
        assert_eq!(result.is_ok(), yes, "Lean {case}: {result:?}");
        if let Err(error) = result {
            assert!(error.to_string().contains("refused"), "{case}: {error}");
        }
    };
    check("equal", &allowed, true);
    let mut signed = allowed.clone();
    signed
        .resources
        .get_mut("Web/Api")
        .unwrap()
        .access
        .bindings
        .insert("threshold".into(), json!({"minimum": -0.0}));
    check("sign of floating-point zero", &signed, false);
    let mut narrower = allowed.clone();
    narrower.resources.remove("Data");
    let entry = narrower.resources.get_mut("Web/Api").unwrap();
    entry.imports.clear();
    entry.access.secrets.clear();
    entry.access.bindings.clear();
    check("narrower", &narrower, true);
    macro_rules! deny {
        ($entry:ident, $change:expr) => {{
            let mut expanded = allowed.clone();
            let $entry = expanded.resources.get_mut("Web/Api").unwrap();
            $change;
            check(stringify!($change), &expanded, false);
        }};
    }
    deny!(p, p.provider.local = true);
    deny!(p, p.provider.name = Some("west".into()));
    deny!(p, p.lookup = true);
    deny!(p, p.kind = "Other".into());
    deny!(p, p.version = None);
    deny!(p, p.version = Some(983));
    deny!(p, p.target = None);
    deny!(p, p.target = Some(String::new()));
    deny!(p, p.target = Some("other".into()));
    deny!(p, p.destination = Some("new-account".into()));
    deny!(p, p.access.additional = None);
    deny!(p, p.access.additional = Some(json!(null)));
    deny!(
        p,
        p.access.additional = Some(json!({"logging":true,"scope":"all"}))
    );
    deny!(
        p,
        p.access
            .bindings
            .insert("nested.store".into(), json!([{"action":"write"}]))
    );
    deny!(
        p,
        p.access.secrets.insert(SecretUse {
            pointer: "/other".into(),
            ..token.clone()
        })
    );
    deny!(
        p,
        p.access.secrets.insert(SecretUse {
            name: "OTHER".into(),
            ..token.clone()
        })
    );
    deny!(
        p,
        p.imports.insert(ImportUse {
            pointer: "/props/label".into(),
            ..imported.clone()
        })
    );
    let mut changed = allowed.clone();
    changed.secret_outputs.insert(token);
    check("extra secret output", &changed, false);
    let mut changed = allowed.clone();
    changed.imported_outputs.insert(imported);
    check("extra imported output", &changed, false);
    let mut changed = allowed.clone();
    changed.stage = "prod".into();
    check("different stage", &changed, false);
    let mut changed = allowed.clone();
    changed.stack = "another".into();
    check("different stack", &changed, false);
    let mut changed = allowed.clone();
    changed.format = "future.format".into();
    check("different format", &changed, false);
    let mut changed = allowed.clone();
    changed
        .resources
        .insert("Unknown".into(), changed.resources["Data"].clone());
    check("unapproved resource", &changed, false);
    let mut changed = allowed.clone();
    changed.resolved = false;
    check("symbolic", &changed, false);
    Ok(())
}

#[tokio::test]
async fn a_closed_host_only_reviews_registered_sources_and_never_reruns_authoring() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static READS: AtomicUsize = AtomicUsize::new(0);
    const VALUE: &str = "test-host-only-material";

    struct PrivateSource;
    impl spelter::SecretSource for PrivateSource {
        const NAME: &'static str = "SPELTER_TEST_CUSTOM_SOURCE";
        fn read() -> Result<Secret<String>> {
            READS.fetch_add(1, Ordering::SeqCst);
            Ok(Secret::new(VALUE.to_owned()))
        }
    }

    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = common::keyed(&cloud, &state).program(|cx| async move {
        cx.add(Widget::new("Link").name("storage").token(PrivateSource));
        Ok(())
    });
    let document = app.closed_document(&options()).await?;
    assert_eq!(READS.load(Ordering::SeqCst), 0);
    let Err(err) = app.review_document(document.clone(), &options()).await else {
        panic!("host accepted a credential chosen by the document")
    };
    assert!(err.to_string().contains("provide_secret"), "{err}");
    assert_eq!(READS.load(Ordering::SeqCst), 0);

    let host = common::keyed(&cloud, &state)
        .provide_secret::<PrivateSource>()
        .program(|_| async { Err::<(), _>(spelter::Error::invalid("authoring ran")) });
    let (_, saved) = host.review_document(document, &options()).await?;
    assert!(!to_value(&saved)?.to_string().contains(VALUE));
    assert!(cloud.log().is_empty());
    let (_, receipt) = apply(&host, &saved).await?;
    assert_eq!(receipt.effects.len(), 1);
    assert!(!to_value(&receipt)?.to_string().contains(VALUE));
    assert_eq!(cloud.get("storage").unwrap().token.as_deref(), Some(VALUE));

    let both = common::keyed(&cloud, &state)
        .provide_secret::<PrivateSource>()
        .program(|cx| async move {
            cx.add(Widget::new("Link").name("storage").token(PrivateSource));
            Ok(())
        });
    assert!(both.save_plan(&options()).await?.0.is_noop());
    Ok(())
}

#[tokio::test]
async fn two_secret_implementations_cannot_silently_change_each_others_reads() {
    spelter::secret! { One = "SAME_NAME"; Other = "SAME_NAME"; }
    for registered in [true, false] {
        let stack = common::keyed(&Cloud::default(), &MemoryState::new());
        let stack = if registered {
            stack.provide_secret::<One>()
        } else {
            stack
        };
        let app = stack.program(move |cx| async move {
            if !registered {
                cx.add(Widget::new("One").token(One));
            }
            cx.add(Widget::new("Other").token(Other));
            Ok(())
        });
        let err = app.document(&options()).await.unwrap_err();
        assert!(err.to_string().contains("SAME_NAME"), "{err}");
    }
}

#[tokio::test]
async fn a_rotated_env_file_is_seen_without_restarting_the_host() -> Result<()> {
    const TEST: &str = "approval::a_rotated_env_file_is_seen_without_restarting_the_host";
    const KEY: &str = "SPELTER_TEST_FILE_READER";
    const MARKER: &str = "SPELTER_TEST_DOTENV_DIRECTORY";
    let Some(path) = std::env::var_os(MARKER) else {
        let dir = tempfile::tempdir()?;
        let result = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST])
            .current_dir(dir.path())
            .env_remove(KEY)
            .env(MARKER, dir.path())
            .output()?;
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        return Ok(());
    };
    assert_eq!(
        std::env::current_dir()?,
        std::path::PathBuf::from(path).canonicalize()?
    );
    let mut temporary = tempfile::NamedTempFile::new_in(".")?;
    use std::io::Write;
    writeln!(temporary, "{KEY}=first")?;
    let file = temporary
        .persist_noclobber(".env")
        .expect("private test directory");
    drop(file);
    spelter::secret! { Editor = "SPELTER_TEST_FILE_READER"; }
    let cloud = Cloud::default();
    let app = common::keyed(&cloud, &MemoryState::new()).program(|cx| async move {
        cx.add(Widget::new("Site").token(Editor));
        Ok(())
    });
    let (_, review) = app.save_plan(&options()).await?;
    std::fs::write(".env", format!("{KEY}=rotated"))?;
    assert!(apply(&app, &review).await.is_err());
    assert!(cloud.log().is_empty());
    let (_, current) = app.save_plan(&options()).await?;
    apply(&app, &current).await?;
    assert_eq!(
        cloud.get(&cloud.names()[0]).unwrap().token.as_deref(),
        Some("rotated")
    );
    Ok(())
}

#[tokio::test]
async fn an_update_cannot_silently_recreate_a_target_that_disappears_after_review() -> Result<()> {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Kept").name("existing"));
        Ok(())
    })
    .deploy(&options())
    .await?;
    cloud.clear_log();
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("First").name("other"));
        cx.add(Widget::new("Kept").name("existing").size(8_u32));
        Ok(())
    });
    let (plan, saved) = app.save_plan(&options()).await?;
    assert_eq!(plan.change("Kept").unwrap().action, Action::Update);
    let before = app.resources(&options()).await?;
    cloud.0.lock().unwrap().widgets.remove("existing");
    assert!(
        apply(&app, &saved).await.is_err(),
        "reviewed an update, provider calls were {:?}",
        cloud.log()
    );
    assert!(cloud.log().is_empty());
    assert_eq!(app.resources(&options()).await?, before);
    let (fresh, approved) = app.save_plan(&options()).await?;
    assert_eq!(fresh.change("Kept").unwrap().action, Action::Create);
    let (_, receipt) = apply(&app, &approved).await?;
    approved.verify_receipt(&receipt)?;
    assert_eq!(cloud.get("existing").unwrap().size, 8);
    assert!(app.save_plan(&options()).await?.0.is_noop());
    Ok(())
}

#[tokio::test]
async fn retry_cannot_replay_confirmed_creates_or_updates_after_later_drift() -> Result<()> {
    for created in [true, false] {
        let cloud = Cloud::default();
        let state = MemoryState::new();
        let configure = |size| {
            app(&cloud, &state, move |cx| async move {
                cx.add(Widget::new("Link").name("storage").size(size));
                Ok(())
            })
        };
        if !created {
            configure(1_u32).deploy(&options()).await?;
        }
        let app = configure(8_u32);
        let (_, saved) = app.save_plan(&options()).await?;
        apply(&app, &saved).await?;
        assert!(apply(&app, &saved).await?.1.effects.is_empty());
        cloud.clear_log();
        let before = app.resources(&options()).await?;
        if created {
            cloud.0.lock().unwrap().widgets.remove("storage");
        } else {
            cloud
                .0
                .lock()
                .unwrap()
                .widgets
                .get_mut("storage")
                .unwrap()
                .size = 2;
        }
        assert!(
            apply(&app, &saved).await.is_err(),
            "old approval repeated {:?}",
            cloud.log()
        );
        assert!(cloud.log().is_empty());
        assert_eq!(app.resources(&options()).await?, before);
        let (_, fresh) = app.save_plan(&options()).await?;
        assert_ne!(saved.digest(), fresh.digest());
        apply(&app, &fresh).await?;
        assert_eq!(cloud.get("storage").unwrap().size, 8);
    }
    Ok(())
}

#[tokio::test]
async fn the_display_must_account_for_every_deletion_even_in_a_self_consistent_file() -> Result<()>
{
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let original = stack(&cloud, &state);
    let opts = options();
    original.deploy(&opts).await?;
    let (_, saved) = original
        .review_document(Document::empty("test", "unit"), &opts)
        .await?;
    let mut value = to_value(&saved)?;
    assert_eq!(saved.effects().len(), 3);
    for alteration in ["omit", "extra", "reorder", "mask"] {
        let mut file = value.clone();
        let data = &mut file["review"];
        match alteration {
            "omit" => {
                data["changes"].as_array_mut().unwrap().remove(0);
            }
            "extra" => {
                data["removed"].as_array_mut().unwrap().pop();
            }
            "reorder" => {
                data["changes"][0]["removals"][0]["disposition"] = json!("before_replacement")
            }
            "mask" => data["changes"][0]["removals"][0]["target"] = json!("elsewhere"),
            _ => unreachable!(),
        }
        data.sort_all_objects();
        file["sha256"] = json!(spelter::Artifact::content_digest(
            spelter::serde_json::to_vec(data)?
        ));
        assert!(SavedPlan::read(file).is_err(), "{alteration}");
    }
    value["review"].sort_all_objects();
    assert_eq!(SavedPlan::read(value)?.effects().len(), 3);
    Ok(())
}

#[tokio::test]
async fn management_changes_cannot_hide_behind_a_provider_noop() -> Result<()> {
    let state = MemoryState::new();
    let cloud = Cloud::default();
    let guarded = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Site").protect());
        cx.add(Widget::new("Archive").retain());
        cx.add(Widget::new("Records"));
        Ok(())
    });
    guarded.deploy(&options()).await?;
    let release = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Site"));
        cx.add(Widget::new("Archive"));
        cx.add(Widget::new("Records").destroy());
        Ok(())
    });
    let before = release.resources(&options()).await?;
    let (_, review) = release.save_plan(&options()).await?;
    assert!(review.effects().is_empty());
    assert!(review.render(false).contains("disable deletion protection"));
    assert!(review.render(false).contains("deleted on removal"));
    assert!(
        review
            .render(false)
            .contains("deleted on removal, with whatever it holds")
    );
    for (index, (field, value)) in [
        ("protect", json!(false)),
        ("on_removal", json!("delete")),
        ("on_removal", json!("destroy")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut file = to_value(&review)?;
        let data = &mut file["review"];
        let change = data["changes"][index].as_object_mut().unwrap();
        assert_eq!(change.remove(field), Some(value));
        data.sort_all_objects();
        file["sha256"] = json!(spelter::Artifact::content_digest(
            spelter::serde_json::to_vec(data)?
        ));
        assert!(SavedPlan::read(file).is_err(), "hidden {field}");
    }
    assert_eq!(release.resources(&options()).await?, before);
    let read = SavedPlan::read(to_value(&review)?)?;
    for _ in 0..2 {
        let (_, receipt) = apply(&release, &read).await?;
        assert!(receipt.effects.is_empty());
    }
    assert!(release.plan(&options()).await?.is_noop());
    release.destroy(&options()).await?;
    assert!(cloud.names().is_empty());
    Ok(())
}

#[tokio::test]
async fn verdict_reports_independent_refusals_without_repeating_statement_contents() -> Result<()> {
    use spelter::{ImportUse, PolicyViolation::*, SecretUse};
    let cloud = Cloud::default();
    cloud.0.lock().unwrap().access = Some(json!({"logging": true}));
    let (_, plan) = stack(&cloud, &MemoryState::new())
        .save_plan(&options())
        .await?;
    let mut policy = plan.permissions()?;
    policy.resources.remove("Data");
    let mut request = plan.permissions()?;
    let entry = request.resources.get_mut("Web/Api").unwrap();
    entry.kind = "Other".into();
    entry.lookup = true;
    entry.provider.name = Some("east".into());
    entry.version = Some(98);
    entry.target = None;
    entry.access.additional = Some(json!({"scope":"new-opaque-statement"}));
    entry
        .access
        .bindings
        .insert("db.query".into(), json!("new-opaque-binding"));
    let token = SecretUse {
        name: "TOKEN".into(),
        pointer: "/props/token".into(),
    };
    let imported: ImportUse = spelter::serde_json::from_value(json!({
        "reference":{"stack":"registry", "stage":"prod", "source":{"output":"key"}},
        "pointer":"/props/registry"
    }))?;
    entry.access.secrets.insert(token.clone());
    entry.imports.insert(imported.clone());
    let gateway = request.resources.get_mut("Gateway").unwrap();
    gateway.version = None;
    gateway.access.additional = None;
    request.secret_outputs.insert(token.clone());
    request.imported_outputs.insert(imported.clone());
    policy.stage = "staging".into();
    policy.stack = "other".into();
    policy.format = "spelter.permissions.v0".into();
    policy.resolved = false;
    let verdict = request.compare(&policy);
    assert!(!verdict.authorized());
    assert_eq!(
        verdict.stack,
        [
            Format,
            Stack,
            Stage,
            Unresolved,
            Import(imported.clone()),
            Secret(token.clone())
        ]
    );
    assert_eq!(verdict.resources["Data"], [MissingResource]);
    assert_eq!(verdict.resources["Gateway"], [MissingVersion, Unreported]);
    let changes = &verdict.resources["Web/Api"];
    assert_eq!(
        changes,
        &[
            MissingTarget,
            Kind,
            Lookup,
            Provider {
                approved: policy.resources["Web/Api"].provider.clone(),
                requested: request.resources["Web/Api"].provider.clone()
            },
            Version {
                approved: policy.resources["Web/Api"].version,
                requested: 98
            },
            Import(imported),
            ProviderAccess,
            Binding {
                field: "db.query".into()
            },
            Secret(token)
        ]
    );
    let json = to_value(&verdict)?;
    assert_eq!(json["stack"][4]["reference"]["stack"], "registry");
    assert_eq!(json["stack"][5]["name"], "TOKEN");
    assert_eq!(json["stack"][5]["pointer"], "/props/token");
    assert_eq!(json["resources"]["Web/Api"][7]["field"], "db.query");
    let refusal = request.check(&policy).unwrap_err().to_string();
    assert!(
        refusal.contains("db.query") && refusal.contains("TOKEN") && refusal.contains("Gateway")
    );
    assert!(!refusal.contains("new-opaque"));
    assert!(!json.to_string().contains("new-opaque"));
    Ok(())
}

#[tokio::test]
async fn the_plan_and_policy_compare_the_same_opaque_json_as_the_proof() -> Result<()> {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let program = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Site").name("editor"));
        Ok(())
    });
    cloud.0.lock().unwrap().access = Some(json!({"scope":{"min": 0.0, "max": 7}}));
    let (_, create) = program.save_plan(&options()).await?;
    apply(&program, &create).await?;
    cloud.0.lock().unwrap().access = Some(json!({"scope":{"max": 7, "min": 0.0}}));
    assert!(program.plan(&options()).await?.is_noop());
    cloud.0.lock().unwrap().access = Some(json!({"scope":{"max": 7, "min": -0.0}}));
    let (plan, next) = program.save_plan(&options()).await?;
    let site = plan.change("Site").unwrap();
    assert_eq!(site.action, Action::Update);
    assert!(site.access.as_ref().unwrap().requires_review);
    assert!(
        plan.to_string()
            .contains("provider access.scope.min  0.0 → -0.0"),
        "{plan}"
    );
    let verdict = next.permissions()?.compare(&create.permissions()?);
    assert_eq!(
        verdict.resources["Site"],
        [spelter::PolicyViolation::ProviderAccess]
    );
    Ok(())
}

#[tokio::test]
async fn floats_read_back_from_state_and_a_saved_plan_as_they_were_written() {
    let dir = tempfile::tempdir().unwrap();
    let state = spelter::LocalState::new(dir.path());
    let app = |floats: &[f64]| {
        let floats = floats.to_vec();
        Stack::new("floats")
            .state_key(spelter::Secret::new([7; 32]))
            .state(state.clone())
            .program(move |_| {
                let floats = floats.clone();
                async move { Ok(outputs! { floats: floats }) }
            })
    };
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let floats: Vec<f64> = (0..200)
        .map(|_| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 11) as f64 / (1u64 << 53) as f64
        })
        .collect();
    app(&floats).deploy(&options()).await.unwrap();
    let plan = app(&floats).plan(&options()).await.unwrap();
    assert!(plan.is_noop(), "{plan}");
    let thirds: Vec<f64> = floats.iter().map(|float| float / 3.0).collect();
    let (_, saved) = app(&thirds).save_plan(&options()).await.unwrap();
    let file = spelter::serde_json::to_string(&saved).unwrap();
    let read = SavedPlan::read(spelter::serde_json::from_str(&file).unwrap()).unwrap();
    apply(&app(&thirds), &read).await.unwrap();
    assert!(app(&thirds).plan(&options()).await.unwrap().is_noop());
}
