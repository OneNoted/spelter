mod common;

use common::{Cloud, Widget};
use spelter::futures::FutureExt;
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
    let (a, b) = tokio::join!(suite.run(check), suite.run(check));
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

#[tokio::test]
async fn dev_deploy_reload_and_teardown_never_read_the_configured_source() -> Result<()> {
    use spelter::StateStore;
    let app = Stack::new("suite")
        .state(MemoryState::new())
        .key_source(spelter::LocalKey::passphrase(|| {
            panic!("read the real passphrase")
        }))
        .program(|cx| async move {
            cx.add(Widget::new("Data"));
            Ok(())
        });
    let local = Cloud::default();
    let scratch = MemoryState::new();
    let first = app.deploy_dev("dev", local.clone(), &scratch).await?;
    assert_eq!(first.action("Data"), Some(Action::Create));
    let key = scratch.wrapped_key("suite", "dev").await?.unwrap();
    assert_eq!(key.source, "raw");
    let doc = app.dev_document("dev").await?;
    let again = app
        .deploy_dev_document("dev", doc, local.clone(), &scratch)
        .await?;
    assert_eq!(again.action("Data"), Some(Action::Noop));
    assert_eq!(scratch.wrapped_key("suite", "dev").await?, Some(key));
    app.destroy_dev_document("dev", local.clone(), &scratch)
        .await?;
    assert!(local.names().is_empty());
    assert!(app.stages().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn cached_dev_uses_only_its_own_private_key_across_rebuilds() -> Result<()> {
    let app = || {
        Stack::new("suite")
            .key_source_with(|| -> spelter::LocalKey { panic!("constructed the real source") })
            .program(|cx| async move {
                cx.add(Widget::new("Data"));
                Ok(())
            })
    };
    let local = Cloud::default();
    let cache = tempfile::tempdir()?;
    let deploy = || async {
        app()
            .deploy_dev_cached("dev", local.clone(), cache.path())
            .await
    };
    local.fail(&["Data"]);
    for error in [
        deploy().await.unwrap_err(),
        app()
            .deploy_dev("dev", local.clone(), &MemoryState::new())
            .await
            .unwrap_err(),
    ] {
        let text = error.to_string();
        assert!(
            text.contains("the pretend cloud refused Data")
                && !text.contains("Dev cache")
                && !text.contains("process-local key"),
            "{text}"
        );
    }
    local.fail(&[]);
    assert_eq!(deploy().await?.action("Data"), Some(Action::Create));
    let path = cache.path().join("dev.key");
    let key = std::fs::read(&path)?;
    assert_eq!(key.len(), 32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o077, 0);
    }
    assert_eq!(deploy().await?.action("Data"), Some(Action::Noop));
    let other = tempfile::tempdir()?;
    app()
        .deploy_dev_cached("dev", Cloud::default(), other.path())
        .await?;
    let other_key = std::fs::read(other.path().join("dev.key"))?;
    assert_ne!(other_key, key);
    for replacement in [Some(other_key), Some(key[..31].to_vec()), None] {
        let damaged = replacement.as_ref().is_some_and(|data| data.len() == 31);
        match replacement {
            Some(data) => std::fs::write(&path, data)?,
            None => std::fs::remove_file(&path)?,
        }
        let error = deploy().await.unwrap_err().to_string();
        assert!(
            error.contains("only ran local tools") && error.contains("remote objects"),
            "{error}"
        );
        if damaged {
            assert_eq!(std::fs::read(&path)?, key[..31]);
        }
        std::fs::write(&path, &key)?;
        assert_eq!(deploy().await?.action("Data"), Some(Action::Noop));
    }
    Ok(())
}

#[tokio::test]
async fn stale_scratch_recovery_respects_locks_and_remote_rows() -> Result<()> {
    use spelter::{LocalState, StateStore};
    let cache = tempfile::tempdir()?;
    let state = LocalState::new(cache.path().join("state"));
    let cloud = Cloud::default();
    let app = Stack::new("suite")
        .state(state.clone())
        .provide(cloud.clone())
        .program(|cx| async move {
            cx.add(Widget::new("Data"));
            Ok(())
        });
    let opts = Options::stage("dev");
    app.deploy(&opts).await?;
    let before = app.export_state(&opts).await?;
    let dev = || app.deploy_dev_cached("dev", Cloud::default(), cache.path());
    let held = state.lock("suite", "dev").await?;
    let error = dev().await.unwrap_err().to_string();
    assert!(error.contains("another deploy"), "{error}");
    drop(held);
    let error = dev().await.unwrap_err().to_string();
    assert!(
        error.contains(cache.path().join("state/suite/dev").to_str().unwrap())
            && error.contains("remote objects"),
        "{error}"
    );
    assert_eq!(app.export_state(&opts).await?, before);
    Ok(())
}

#[tokio::test]
async fn opening_a_damaged_dev_cache_never_discards_it() -> Result<()> {
    use spelter::serde_json::{Value, from_slice, json, to_vec};
    use std::fs;
    let app = Stack::new("suite").program(|cx| async move {
        cx.add(Widget::new("Data"));
        Ok(())
    });
    let cache = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let run = || app.deploy_dev_cached("dev", cloud.clone(), cache.path());
    run().await?;
    let dir = cache.path().join("state/suite/dev");
    let path = dir.join("resources/Data.json");
    let marker = dir.join("resources/$format.json");
    let key = dir.join("key.json");
    let original = fs::read(&path)?;
    let wrapped = fs::read(&key)?;
    let format = fs::read(&marker)?;
    for case in [
        "future",
        "unreadable",
        "invalid remote",
        "retired",
        "local checkpoint",
        "no marker or key",
        "wrong source",
        "broken envelope",
        "bad fingerprint",
    ] {
        let mut row: Value = from_slice(&original)?;
        fs::write(&key, &wrapped)?;
        fs::write(&marker, &format)?;
        match case {
            "future" => fs::write(&marker, b"444")?,
            "unreadable" => fs::write(&path, b"{")?,
            "invalid remote" => {
                row["current"]["local"] = json!(false);
                row["current"]["attrs"] = Value::Null;
            }
            "retired" => row["retired"] = json!([{"instance":"old","props":{},"local":false}]),
            "local checkpoint" => row["current"]["attrs"] = Value::Null,
            "no marker or key" => fs::remove_file(&marker)?,
            "wrong source" => {
                let mut record: Value = from_slice(&wrapped)?;
                record["source"] = json!("passphrase");
                fs::write(&key, to_vec(&record)?)?;
            }
            "broken envelope" => fs::write(&key, b"{")?,
            "bad fingerprint" => {
                row["current"]["inputs"]["props"]["label"] = json!({"$sealed":"v3:bad"})
            }
            _ => unreachable!(),
        }
        if case != "unreadable" {
            fs::write(&path, to_vec(&row)?)?;
        }
        if !matches!(case, "bad fingerprint" | "broken envelope" | "wrong source") {
            fs::remove_file(&key)?;
        }
        let before = fs::read(&path)?;
        let error = run().await.unwrap_err().to_string();
        for word in [
            dir.to_str().unwrap(),
            "remote objects",
            "delete that directory",
        ] {
            assert!(error.contains(word), "{case}: {error}");
        }
        assert_eq!(fs::read(&path)?, before);
    }
    Ok(())
}

#[tokio::test]
async fn scratch_checks_names_before_taking_the_lock_and_explains_kept_stores() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let invalid = Stack::new("suite").program(|_| async { Ok(()) });
    assert!(
        invalid
            .deploy_dev_cached("bad/name", Cloud::default(), dir.path())
            .await
            .is_err()
    );
    assert!(!dir.path().join("state/suite").exists());
    let state = MemoryState::new();
    let app = Stack::new("suite")
        .state(state.clone())
        .state_key(Secret::new([2; 32]))
        .program(|_| async { Ok(()) });
    app.deploy(&Options::stage("dev")).await?;
    let msg = app
        .deploy_dev("dev", Cloud::default(), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        msg.contains("process-local key")
            && msg.contains("fresh private store")
            && msg.contains("deploy_dev_cached"),
        "{msg}"
    );
    Ok(())
}
