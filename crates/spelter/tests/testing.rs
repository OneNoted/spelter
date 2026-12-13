mod common;

use common::{Cloud, Widget};
use spelter::futures::{FutureExt, join};
use spelter::{Action, Error, MemoryState, Options, prelude::*};
use std::panic::AssertUnwindSafe;

#[tokio::test]
async fn shared_and_concurrent_isolated_stages_keep_their_own_resources() {
    let local = Cloud::default();
    let live = Cloud::default();
    let app = Stack::new("suite")
        .state(MemoryState::new())
        .provide(live.clone())
        .provide_local(local.clone())
        .program(|cx| async move {
            let data = cx.scope("Sub").root().add(Widget::new("Data"));
            cx.add(Widget::new("Remote").remote().label(&data.name));
            Ok(outputs! { name: data.name })
        });
    let suite = app.test().stage("test_ci").local();
    let first = suite.deploy().await.unwrap();
    let name = first.output::<String>("name").unwrap();
    assert_eq!(first.stage, "test_ci");
    assert_eq!(
        suite.deploy().await.unwrap().action("Data"),
        Some(Action::Noop)
    );
    assert_eq!(local.names(), std::slice::from_ref(&name));
    assert_eq!(live.names().len(), 1);
    let list = app
        .list::<Widget>(&Options {
            local: true,
            ..Options::stage("test_ci")
        })
        .await
        .unwrap();
    assert_eq!(list[0].name, name);
    let check = |deployment: spelter::Deployment| async move {
        assert!(deployment.stage.starts_with("test_ci_"));
        tokio::task::yield_now().await;
        deployment.output::<String>("name")
    };
    let (a, b) = join!(suite.run(check), suite.run(check));
    assert_ne!(a.unwrap(), b.unwrap());
    assert_eq!(local.names(), [name]);
    assert_eq!(live.names().len(), 1);
    suite.destroy().await.unwrap();
    assert!(live.names().is_empty() && local.names().is_empty());
}

#[tokio::test]
async fn errors_panics_and_failed_deployments_all_attempt_teardown() {
    let cloud = Cloud::default();
    let app = Stack::new("suite")
        .state(MemoryState::new())
        .provide(cloud.clone())
        .program(|cx| async move {
            let data = cx.add(Widget::new("Data"));
            cx.add(Widget::new("Client").label(&data.name));
            Ok(())
        });
    let suite = app.test().stage("checks");
    let result = suite
        .run(|_| async { Err::<(), _>(Error::msg("check failed")) })
        .await;
    assert!(result.unwrap_err().to_string().contains("check failed"));
    assert!(cloud.names().is_empty());
    let panic = AssertUnwindSafe(suite.run::<(), _, _>(|_| async { panic!("failed assertion") }))
        .catch_unwind()
        .await
        .unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"failed assertion"));
    assert!(cloud.names().is_empty());
    cloud.fail(&["Client"]);
    let err = suite.run(|_| async { Ok(()) }).await.unwrap_err();
    assert!(err.to_string().contains("refused Client"), "{err}");
    assert!(cloud.names().is_empty());
}

#[tokio::test]
async fn dev_keeps_state_and_providers_separate_and_rejects_remote_writes() {
    let local = Cloud::default();
    let live = Cloud::default();
    let private = MemoryState::new();
    let app = Stack::new("suite")
        .state(MemoryState::new())
        .provide(live.clone())
        .program(|cx| async move {
            cx.add(Widget::new("Data"));
            Ok(())
        });
    let stage = "dev_ci";
    let options = Options::stage(stage);
    app.deploy(&options).await.unwrap();
    let before = live.names();
    let first = app
        .deploy_dev(stage, local.clone(), &private)
        .await
        .unwrap();
    assert_eq!(first.action("Data"), Some(Action::Create));
    let widgets = first.resources_of::<Widget>().unwrap();
    assert_eq!(widgets["Data"].name, local.names()[0]);
    assert_eq!(
        app.deploy_dev(stage, local.clone(), &private)
            .await
            .unwrap()
            .action("Data"),
        Some(Action::Noop)
    );
    assert_eq!(local.names().len(), 1);
    assert_eq!(live.names(), before);
    app.destroy(&options).await.unwrap();
    assert!(live.names().is_empty());
    assert_eq!(local.names().len(), 1);

    let remote = Stack::new("other")
        .state(MemoryState::new())
        .provide(live.clone())
        .program(|cx| async move {
            cx.add(Widget::new("Live").remote());
            Ok(())
        });
    assert!(
        remote
            .deploy_dev(stage, local, &private)
            .await
            .unwrap_err()
            .to_string()
            .contains("remote provider")
    );
    assert!(live.names().is_empty());
}

#[tokio::test]
async fn dev_checks_the_stage_under_lock_even_if_it_changed_during_collection() {
    let store = MemoryState::new();
    let live = Cloud::default();
    let app = Stack::new("suite").provide(live.clone()).program({
        let store = store.clone();
        let cloud = live.clone();
        move |_| {
            let other = Stack::new("suite")
                .state(store.clone())
                .provide(cloud.clone())
                .program(|cx| async move {
                    cx.add(Widget::new("Remote"));
                    Ok(())
                });
            async move {
                other.deploy(&Options::stage("dev")).await?;
                Ok(())
            }
        }
    });
    let outcome = app.deploy_dev("dev", Cloud::default(), &store).await;
    assert_eq!(live.names().len(), 1);
    assert!(
        outcome
            .unwrap_err()
            .to_string()
            .contains("remote resources")
    );
}
