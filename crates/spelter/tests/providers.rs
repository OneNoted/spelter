mod common;
use common::{Cloud, Widget, options};
use spelter::prelude::*;
use spelter::{Action, MemoryState, StateStore};

#[tokio::test]
async fn local_and_live_resources_are_distinct_and_mode_switches_clean_up_the_old_provider() {
    let live = Cloud::default();
    let local = Cloud::default();
    local.0.lock().unwrap().destination = Some("emulator".into());
    let state = MemoryState::new();
    let app = |use_local| {
        Stack::new("demo")
            .provide(live.clone())
            .provide_local(local.clone())
            .state(state.clone())
            .program(move |cx| async move {
                let scope = cx.scope("Worker").local();
                let data = Widget::new("Data").name("shared");
                let bucket = scope.add(if use_local { data } else { data.remote() });
                scope.add(Widget::new("Client").name("reader").label(&bucket.name));
                Ok(())
            })
    };
    let deployed = app(false).deploy(&options()).await.unwrap();
    assert_eq!(live.names(), ["shared"]);
    assert_eq!(local.names(), ["reader"]);
    assert_eq!(deployed.action("Worker/Data"), Some(Action::Create));
    let plan = app(true).plan(&options()).await.unwrap();
    assert_eq!(plan.change("Worker/Data").unwrap().action, Action::Replace);
    local.fail(&["Worker/Data"]);
    assert!(app(true).deploy(&options()).await.is_err());
    assert_eq!(live.names(), ["shared"]);
    local.fail(&[]);
    app(true).deploy(&options()).await.unwrap();
    assert!(live.names().is_empty());
    assert_eq!(local.names(), ["reader", "shared"]);
    assert!(app(true).plan(&options()).await.unwrap().is_noop());
    app(false).deploy(&options()).await.unwrap();
    assert_eq!(live.names(), ["shared"]);
    assert_eq!(local.names(), ["reader"]);
    app(false).destroy(&options()).await.unwrap();
    assert!(live.names().is_empty() && local.names().is_empty());
}

#[tokio::test]
async fn local_never_silently_uses_a_live_provider() {
    let live = Cloud::default();
    let app = Stack::new("demo")
        .provide(live.clone())
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.add(Widget::new("Data").local());
            Ok(())
        });
    assert!(
        app.deploy(&options())
            .await
            .unwrap_err()
            .to_string()
            .contains("local provider")
    );
    assert!(live.log().is_empty());
}

#[tokio::test]
async fn a_type_alias_and_new_provider_version_reconcile_once_and_keep_the_same_object() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = Stack::new("demo")
        .provide(cloud.clone())
        .state(state.clone())
        .program(|cx| async move {
            cx.add(Widget::new("Data"));
            Ok(())
        });
    app.deploy(&options()).await.unwrap();
    let row = app.resources(&options()).await.unwrap().pop().unwrap();
    let row = schema(&row, "Legacy.Widget", 0, false);
    state
        .put(
            state.lock("demo", "unit").await.unwrap().token(),
            "demo",
            "unit",
            &row,
        )
        .await
        .unwrap();
    cloud.clear_log();
    assert_eq!(
        app.deploy(&options()).await.unwrap().action("Data"),
        Some(Action::Update)
    );
    let new = app.resources(&options()).await.unwrap().pop().unwrap();
    assert_eq!(new.kind(), "Test.Widget");
    assert_eq!(new.current().instance(), row.current().instance());
    assert_eq!(new.current().version(), 1);
    assert_eq!(cloud.log(), ["observe Data"]);
    assert!(app.plan(&options()).await.unwrap().is_noop());
    let row = schema(&row, row.kind(), 2, false);
    state
        .put(
            state.lock("demo", "unit").await.unwrap().token(),
            "demo",
            "unit",
            &row,
        )
        .await
        .unwrap();
    assert!(
        app.plan(&options())
            .await
            .unwrap_err()
            .to_string()
            .contains("version")
    );
}

#[tokio::test]
async fn list_includes_unmanaged_objects_and_protection_reaches_destructive_in_place_updates() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    cloud.insert_foreign("manual");
    let app = |size: u32, protect: bool| {
        Stack::new("demo")
            .provide(cloud.clone())
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(
                    Widget::new("Data")
                        .name("managed")
                        .size(size)
                        .protect_if(protect),
                );
                Ok(())
            })
    };
    let big = app(10, true);
    let opts = options();
    assert_eq!(big.list::<Widget>(&opts).await.unwrap()[0].name, "manual");
    assert!(big.resources(&opts).await.unwrap().is_empty());
    big.deploy(&opts).await.unwrap();
    assert_eq!(big.list::<Widget>(&opts).await.unwrap().len(), 2);
    let error = app(1, false).deploy(&opts).await.unwrap_err();
    assert!(error.to_string().contains("cannot shrink"));
    assert_eq!(cloud.get("managed").unwrap().size, 10);
    app(10, false).deploy(&opts).await.unwrap();
    app(1, false).deploy(&opts).await.unwrap();
    assert_eq!(cloud.get("managed").unwrap().size, 1);
    big.destroy(&opts).await.unwrap();
    assert_eq!(cloud.names(), ["manual"]);
}

#[tokio::test]
async fn duplicate_and_missing_configs_stop_before_any_writes() {
    let a = Cloud::default();
    let b = Cloud::default();
    for stack in [
        Stack::new("demo").provide(a.clone()).provide(b.clone()),
        Stack::new("demo")
            .provide_as("east", a.clone())
            .provide_as("east", b.clone()),
        Stack::new("demo")
            .provide_local(a.clone())
            .provide_local(b.clone()),
        Stack::new("demo").provide_as("", a.clone()),
    ] {
        let app = stack.state(MemoryState::new()).program(|cx| async move {
            cx.add(Widget::new("Data"));
            Ok(())
        });
        let error = app.deploy(&options()).await.unwrap_err();
        assert!(error.to_string().contains("provider"), "{error}");
    }
    for local in [false, true] {
        let app = Stack::new("demo")
            .provide(a.clone())
            .provide_as("east", b.clone())
            .state(MemoryState::new())
            .program(move |cx| async move {
                cx.add(Widget::new("Valid"));
                cx.add(if local {
                    Widget::new("Bad").provider("east").local()
                } else {
                    Widget::new("Bad").provider("typo")
                });
                Ok(())
            });
        assert!(
            app.deploy(&options())
                .await
                .unwrap_err()
                .to_string()
                .contains("configuration")
        );
    }
    assert!(a.log().is_empty() && b.log().is_empty());
}

#[tokio::test]
async fn named_configs_are_inherited_overridable_and_preserved_across_state_operations() {
    let west = Cloud::default();
    let east = Cloud::default();
    west.0.lock().unwrap().destination = Some("west.test".into());
    east.0.lock().unwrap().destination = Some("east.test".into());
    let local = Cloud::default();
    local.0.lock().unwrap().destination = Some("emulator".into());
    let state = MemoryState::new();
    let configured = || {
        Stack::new("demo")
            .state(state.clone())
            .provide_as("west", west.clone())
            .provide_as("east", east.clone())
            .provide_local_as("east", local.clone())
    };
    let app = configured().program(|cx| async move {
        let web = cx.with_provider::<Cloud>("east").scope("web");
        web.add(Widget::new("Replica").name("shared").size(2u32));
        web.add(
            Widget::new("Primary")
                .provider("west")
                .name("shared")
                .size(3u32),
        );
        web.add(Widget::new("Preview").local().name("shared").size(4u32));
        Ok(())
    });
    let doc = app.document(&options()).await.unwrap();
    assert_eq!(doc.write()["resources"][0]["provider"], "east");
    assert_eq!(doc, spelter::Document::read(&doc.write()).unwrap());
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.change("web/Primary").unwrap().provider.name.as_deref(),
        Some("west")
    );
    app.deploy(&options()).await.unwrap();
    assert_eq!(east.get("shared").unwrap().size, 2);
    assert_eq!(west.get("shared").unwrap().size, 3);
    assert_eq!(local.get("shared").unwrap().size, 4);
    assert!(app.plan(&options()).await.unwrap().is_noop());
    let empty = configured().program(|_| async { Ok(()) });
    east.0.lock().unwrap().widgets.clear();
    empty.repair(&options()).await.unwrap();
    assert_eq!(east.get("shared").unwrap().size, 2);
    assert_eq!(west.get("shared").unwrap().size, 3);
    empty.destroy(&options()).await.unwrap();
    assert!(west.names().is_empty() && east.names().is_empty() && local.names().is_empty());
}

#[tokio::test]
async fn interrupted_move_requires_both_configurations_for_cleanup() {
    let old = Cloud::default();
    let new = Cloud::default();
    old.0.lock().unwrap().destination = Some("before.test".into());
    new.0.lock().unwrap().destination = Some("after.test".into());
    let state = MemoryState::new();
    let app = |target: &'static str, both| {
        let mut stack = Stack::new("demo")
            .state(state.clone())
            .provide_as("new", new.clone());
        if both {
            stack = stack.provide_as("old", old.clone());
        }
        stack.program(move |cx| async move {
            cx.add(Widget::new("Data").name("shared").provider(target));
            Ok(())
        })
    };
    let opts = options();
    app("old", true).deploy(&opts).await.unwrap();
    let review = |app: spelter::App| async move {
        let (plan, saved) = app.save_plan(&options()).await.unwrap();
        let text = plan.render(false);
        assert!(
            text.contains("delete after deployment \"shared\""),
            "{text}"
        );
        assert!(text.contains("provider old at before.test"), "{text}");
        assert!(text.contains("after.test"), "{text}");
        assert_eq!(text, saved.render(false));
        let deletes: Vec<_> = saved
            .effects()
            .into_iter()
            .filter(|op| op.action == Action::Delete)
            .collect();
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0].destination.as_deref(), Some("before.test"));
    };
    review(app("new", true)).await;
    new.clear_log();
    new.fail(&["Data"]);
    assert!(app("new", true).deploy(&opts).await.is_err());
    let row = app("new", true)
        .resources(&opts)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(row.current().provider().name.as_deref(), Some("new"));
    assert_eq!(row.retired()[0].provider().name.as_deref(), Some("old"));
    new.fail(&[]);
    let error = app("new", false).deploy(&opts).await.unwrap_err();
    assert!(error.to_string().contains("old"), "{error}");
    assert!(new.log().is_empty());
    assert_eq!(old.names(), ["shared"]);
    review(app("new", true)).await;
    app("new", true).deploy(&opts).await.unwrap();
    assert!(old.names().is_empty());
    assert_eq!(new.names(), ["shared"]);
    app("new", false).destroy(&opts).await.unwrap();
    assert!(new.names().is_empty());
}

#[tokio::test]
async fn an_alias_cannot_silently_change_its_account_or_mask_a_collision() {
    let a = Cloud::default();
    let b = Cloud::default();
    a.0.lock().unwrap().destination = Some("tenant-a".into());
    b.0.lock().unwrap().destination = Some("tenant-b".into());
    let state = MemoryState::new();
    let app = |target: &Cloud| {
        Stack::new("demo")
            .state(state.clone())
            .provide_as("primary", target.clone())
            .program(|cx| async move {
                cx.add(Widget::new("Db").name("data").provider("primary"));
                Ok(())
            })
    };
    let opts = options();
    let plan = app(&a).plan(&opts).await.unwrap();
    assert_eq!(
        plan.change("Db").unwrap().destination.as_deref(),
        Some("tenant-a")
    );
    app(&a).deploy(&opts).await.unwrap();
    assert_eq!(
        app(&a)
            .list_config("Test.Widget", Some("primary"), &opts)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        app(&b)
            .deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("tenant-a")
    );
    assert!(app(&b).drift(&opts).await.is_err());
    assert!(app(&b).destroy(&opts).await.is_err());
    assert!(b.log().is_empty());
    assert_eq!(a.names(), ["data"]);
    let both = Stack::new("demo")
        .state(state)
        .provide_as("primary", a.clone())
        .provide_as("another", a.clone())
        .program(|cx| async move {
            // Even explicit adoption cannot give the same physical object
            // to a second client while the first still owns it.
            cx.add(
                Widget::new("Db")
                    .name("data")
                    .provider("another")
                    .adopt_if(true),
            );
            Ok(())
        });
    assert!(
        both.plan(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("same physical object")
    );
}

#[tokio::test]
async fn upgrades_preserve_references_and_only_commit_after_approval() {
    let service = Cloud::default();
    let state = MemoryState::new();
    let app = Stack::new("demo")
        .provide(service.clone())
        .state(state.clone())
        .program(|cx| async move {
            let a = cx.add(Widget::new("A").name("a"));
            cx.add(Widget::new("B").name(&a.arn));
            Ok(())
        });
    let opts = options();
    app.deploy(&opts).await.unwrap();
    let row = app
        .resources(&opts)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id() == "B")
        .unwrap();
    let row = schema(&row, row.kind(), 0, true);
    assert_eq!(row.links()[0].pointer, "/props/legacy_name");
    state
        .put(
            state.lock("demo", "unit").await.unwrap().token(),
            "demo",
            "unit",
            &row,
        )
        .await
        .unwrap();
    let plan = app.plan(&opts).await.unwrap();
    assert_eq!(plan.change("B").unwrap().action, Action::Update);
    assert!(app.resources(&opts).await.unwrap().contains(&row));
    app.deploy(&opts).await.unwrap();
    let new = app
        .resources(&opts)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id() == "B")
        .unwrap();
    assert_eq!(new.current().version(), 1);
    assert_eq!(new.current().instance(), row.current().instance());
    assert_eq!(new.links()[0].pointer, "/props/name");
    assert!(app.plan(&opts).await.unwrap().is_noop());
}

#[tokio::test]
async fn aliases_do_not_split_a_globally_addressed_object() {
    // A provider returning no destination promises its physical key already
    // names the service. This includes Files and Cloudflare's scoped keys.
    let provider = Cloud::default();
    for local in [false, true] {
        let stack = Stack::new("claims")
            .provide(provider.clone())
            .state(MemoryState::new());
        let stack = if local {
            stack.provide_local_as("alias", provider.clone())
        } else {
            stack.provide_as("alias", provider.clone())
        };
        let app = stack.program(move |cx| async move {
            cx.add(Widget::new("First").name("same"));
            let second = Widget::new("Second").provider("alias").name("same");
            cx.add(if local { second.local() } else { second });
            Ok(())
        });
        let result = app.plan(&options()).await;
        assert!(result.is_err(), "two aliases claimed one physical target");
        assert!(app.save_plan(&options()).await.is_err());
        assert!(app.deploy(&options()).await.is_err());
        assert!(provider.log().is_empty());
    }
}

#[tokio::test]
async fn delete_first_uses_the_recorded_owner_at_the_same_address() {
    for saved in [false, true] {
        let cloud = Cloud::default();
        cloud.0.lock().unwrap().delete_first = true;
        let state = MemoryState::new();
        let program = |region: &'static str| {
            common::app(&cloud, &state, move |cx| async move {
                cx.add(
                    Widget::new("Site")
                        .name("fixed")
                        .region(region)
                        .adopt_if(false),
                );
                Ok(())
            })
        };
        let opts = options();
        let original = program("before");
        original.deploy(&opts).await.unwrap();
        let owner = cloud.get("fixed").unwrap().owner.unwrap();
        cloud.clear_log();
        let updated = program("after");
        if saved {
            let (_, review) = updated.save_plan(&opts).await.unwrap();
            let apply = || updated.apply_saved(&review, review.digest(), false);
            cloud.0.lock().unwrap().refuse_delete = true;
            let error = apply().await.unwrap_err();
            assert!(
                error.to_string().contains("deletion interrupted"),
                "{error}"
            );
            assert!(cloud.log().is_empty());
            assert_eq!(cloud.get("fixed").unwrap().owner.as_ref(), Some(&owner));
            cloud.0.lock().unwrap().refuse_delete = false;
            cloud.fail(&["Site"]);
            let error = apply().await.unwrap_err();
            assert!(
                error.to_string().contains("pretend cloud refused"),
                "{error}"
            );
            assert!(cloud.get("fixed").is_none());
            cloud.fail(&[]);
            apply().await.unwrap();
            assert!(apply().await.unwrap().1.effects.is_empty());
        } else {
            updated.deploy(&opts).await.unwrap();
        }
        assert_eq!(cloud.log(), ["delete Site", "create Site"]);
        let live = cloud.get("fixed").unwrap();
        assert_ne!(live.owner.as_ref(), Some(&owner));
        assert_eq!(live.region, "after");
        assert!(updated.plan(&opts).await.unwrap().is_noop());
        let (_, review) = original.save_plan(&opts).await.unwrap();
        cloud.clear_log();
        cloud.insert_foreign("fixed");
        assert!(
            original
                .apply_saved(&review, review.digest(), false)
                .await
                .is_err()
        );
        assert!(cloud.get("fixed").unwrap().owner.is_none());
        assert!(cloud.log().is_empty());
    }
}

#[tokio::test]
async fn delete_first_does_not_discard_ownership_information_for_a_different_address() {
    let cloud = Cloud::default();
    cloud.0.lock().unwrap().delete_first = true;
    let state = MemoryState::new();
    let program = |name: &'static str| {
        common::app(&cloud, &state, move |cx| async move {
            cx.add(Widget::new("Site").name(name).region(name).adopt_if(true));
            Ok(())
        })
    };
    program("original").deploy(&options()).await.unwrap();
    cloud.insert_foreign("replacement");
    cloud.clear_log();
    let next = program("replacement");
    // A transfer always needs an explicit, ordinary deployment.
    assert!(next.save_plan(&options()).await.is_err());
    assert!(cloud.log().is_empty());
    next.deploy(&options()).await.unwrap();
    assert!(cloud.get("original").is_none());
    assert!(cloud.get("replacement").unwrap().owner.is_some());
}

// Reproduce a deployment by a different version of the provider.
fn schema(row: &spelter::Row, kind: &str, version: u32, legacy_name: bool) -> spelter::Row {
    let current = row.current();
    let mut inputs = current.inputs().clone();
    let mut recorded = row.recorded();
    if legacy_name {
        spelter::Upgrade {
            from: version,
            props: &mut inputs.props,
            links: &mut recorded.links,
        }
        .rename("name", "legacy_name")
        .unwrap();
    }
    let pending = spelter_core::step(
        None,
        spelter_core::Transition::Create {
            default_provider: row.default_provider(),
            id: row.id().to_owned(),
            kind: kind.to_owned(),
            origin: row.origin().map(str::to_owned),
            retain: row.retain(),
            protect: row.protect(),
            generation: spelter_core::Attempt {
                instance: current.instance().to_owned(),
                naming_id: current.naming_id().map(str::to_owned),
                provider: current.provider().clone(),
                destination: recorded.destination.clone(),
                version,
                secret_inputs: recorded.secret_inputs.clone(),
                inputs: inputs.clone(),
                attrs: None,
                upstream: current.upstream().to_vec(),
            },
        },
    )
    .unwrap()
    .unwrap();
    spelter_core::step(
        Some(&pending),
        spelter_core::Transition::Confirm {
            recorded,
            inputs,
            upstream: current.upstream().to_vec(),
            access: current.access().cloned(),
            encrypted_attrs: current.encrypted_attrs().map(ToOwned::to_owned),
            attrs: current.attrs().unwrap().clone(),
            retain: row.retain(),
            protect: row.protect(),
        },
    )
    .unwrap()
    .unwrap()
}
