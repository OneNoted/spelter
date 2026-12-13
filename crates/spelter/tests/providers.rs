mod common;
use common::{Cloud, Widget, options};
use spelter::prelude::*;
use spelter::{Action, MemoryState, StateStore};

#[tokio::test]
async fn local_and_live_resources_are_distinct_and_mode_switches_clean_up_the_old_provider() {
    let live = Cloud::default();
    let local = Cloud::default();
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
    let mut row = app.resources(&options()).await.unwrap().pop().unwrap();
    row.kind = "Legacy.Widget".into();
    row.current.version = 0;
    state.put("demo", "unit", &row).await.unwrap();
    cloud.clear_log();
    assert_eq!(
        app.deploy(&options()).await.unwrap().action("Data"),
        Some(Action::Update)
    );
    let new = app.resources(&options()).await.unwrap().pop().unwrap();
    assert_eq!(new.kind, "Test.Widget");
    assert_eq!(new.current.instance, row.current.instance);
    assert_eq!(new.current.version, 1);
    assert_eq!(cloud.log(), ["observe Data"]);
    assert!(app.plan(&options()).await.unwrap().is_noop());
    row.current.version = 2;
    state.put("demo", "unit", &row).await.unwrap();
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
