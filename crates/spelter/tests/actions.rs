mod common;
use common::{Cloud, Widget, options};
use spelter::prelude::*;
use spelter::{Action, LocalState, MemoryState, Options};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

#[tokio::test]
async fn a_migration_waits_for_inputs_caches_success_and_orders_dependents() {
    let count = Arc::new(AtomicU32::new(0));
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = |size: u32| {
        let count = count.clone();
        Stack::new("migration")
            .state(state.clone())
            .provide(cloud.clone())
            .program(move |cx| {
                let count = count.clone();
                async move {
                    let db = cx.add(Widget::new("Database").size(size));
                    let migrated = cx.action("Migrate", &db.size, move |n: u32| {
                        let count = count.clone();
                        async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            Ok(n + 10)
                        }
                    });
                    let api = cx.add(Widget::new("Api").size(migrated));
                    Ok(outputs! { size:api.size })
                }
            })
    };
    let plan = app(1).plan(&options()).await.unwrap();
    assert_eq!(plan.change("Migrate").unwrap().action, Action::Run);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let first = app(1).deploy(&options()).await.unwrap();
    assert_eq!(first.output::<u32>("size").unwrap(), 11);
    assert_eq!(
        first
            .changes
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["Database", "Migrate", "Api"]
    );
    assert!(app(1).plan(&options()).await.unwrap().is_noop());
    app(1).deploy(&options()).await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let second = app(3).deploy(&options()).await.unwrap();
    assert_eq!(second.output::<u32>("size").unwrap(), 13);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    app(3)
        .deploy(&Options {
            force: true,
            ..options()
        })
        .await
        .unwrap();
    app(3).destroy(&options()).await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert!(app(3).resources(&options()).await.unwrap().is_empty());
    assert!(cloud.names().is_empty());
}

#[tokio::test]
async fn failure_blocks_downstream_then_retries() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = |fail| {
        Stack::new("demo")
            .provide(cloud.clone())
            .state(state.clone())
            .program(move |cx| async move {
                let version = cx.action("Seed", 2u32, move |n: u32| async move {
                    if fail {
                        spelter::bail!("seed failed")
                    }
                    Ok(n)
                });
                cx.add(Widget::new("Client").size(version));
                Ok(())
            })
    };
    let error = app(true).deploy(&options()).await.unwrap_err();
    assert!(error.to_string().contains("seed failed"));
    assert!(cloud.names().is_empty());
    app(false).deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 1);
    assert!(app(false).plan(&options()).await.unwrap().is_noop());
}

#[tokio::test]
async fn unit_result_survives_process_restart_and_secret_inputs_are_fingerprinted() {
    let root = std::env::temp_dir().join(format!("spelter-action-{}", std::process::id()));
    let app = || {
        Stack::new("demo")
            .state(LocalState::new(&root))
            .program(|cx| async move {
                cx.action(
                    "setup",
                    Secret::new("test-private-token".to_owned()),
                    |secret: Secret| async move {
                        assert_eq!(secret.expose(), "test-private-token");
                        Ok(())
                    },
                );
                Ok(())
            })
    };
    app().deploy(&options()).await.unwrap();
    assert!(app().plan(&options()).await.unwrap().is_noop());
    let saved = app().resources(&options()).await.unwrap();
    assert!(
        !spelter::serde_json::to_string(&saved)
            .unwrap()
            .contains("test-private-token")
    );
    app().destroy(&options()).await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_build_checks_both_file_inputs_and_the_output_before_reuse() {
    use std::fs;
    let root = std::env::temp_dir().join(format!("spelter-build-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let source = root.join("in");
    let target = root.join("out");
    fs::write(&source, "first").unwrap();
    let dir = root.clone();
    let app = Stack::new("build")
        .state(MemoryState::new())
        .program(move |cx| {
            let dir = dir.clone();
            async move {
                let artifact = spelter::Command::new("cp")
                    .arg("in")
                    .arg("out")
                    .cwd(dir)
                    .input("in")
                    .build(&cx, "Copy", "out");
                Ok(outputs! { hash:artifact.map(|a|a.digest) })
            }
        });
    let changes = || async { app.plan(&options()).await.unwrap().count(Action::Run) };
    assert_eq!(changes().await, 1);
    assert!(!target.exists());
    let first = app
        .deploy(&options())
        .await
        .unwrap()
        .output::<String>("hash")
        .unwrap();
    assert_eq!(changes().await, 0);
    fs::write(&target, "altered").unwrap();
    assert_eq!(changes().await, 1);
    app.deploy(&options()).await.unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "first");
    fs::remove_file(&target).unwrap();
    assert_eq!(changes().await, 1);
    fs::write(&source, "second").unwrap();
    let second = app
        .deploy(&options())
        .await
        .unwrap()
        .output::<String>("hash")
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(changes().await, 0);
    app.destroy(&options()).await.unwrap();
    assert_eq!(fs::read_to_string(target).unwrap(), "second");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn default_command_cache_tracks_source_and_parent_lock_but_ignores_build_output() {
    use std::fs;
    let root = std::env::temp_dir().join(format!("spelter-default-memo-{}", std::process::id()));
    let dir = root.join("crate");
    fs::create_dir_all(&dir).unwrap();
    fs::write(root.join("Cargo.lock"), "one").unwrap();
    fs::write(dir.join(".gitignore"), "ignored\n").unwrap();
    fs::write(dir.join("input"), "one").unwrap();
    let app = Stack::new("memo").state(MemoryState::new()).program({
        let dir = dir.clone();
        move |cx| {
            let dir = dir.clone();
            async move {
                spelter::Command::new("cp")
                    .arg("input")
                    .arg("artifact")
                    .cwd(&dir)
                    .build(&cx, "Build", "artifact");
                spelter::Command::new("true")
                    .memo(false)
                    .cwd(&dir)
                    .exec(&cx, "Always");
                Ok(())
            }
        }
    });
    let count = || async { app.plan(&options()).await.unwrap().count(Action::Run) };
    app.deploy(&options()).await.unwrap();
    fs::write(dir.join("ignored"), "noise").unwrap();
    assert_eq!(count().await, 1);
    fs::write(root.join("Cargo.lock"), "two").unwrap();
    assert_eq!(count().await, 2);
    app.deploy(&options()).await.unwrap();
    assert_eq!(count().await, 1);
    fs::write(dir.join("input"), "two").unwrap();
    assert_eq!(count().await, 2);
    fs::remove_dir_all(root).unwrap();
}
