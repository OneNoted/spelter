mod common;
use common::{Cloud, Widget, options};
use spelter::{LocalState, MemoryState, Options, StateStore, prelude::*};
use std::fs;

#[tokio::test]
async fn state_moves_between_stores_with_outputs_and_no_provider_writes() {
    let path = std::env::temp_dir().join(format!("spelter-state-transfer-{}", std::process::id()));
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let program = |cx: Scope| async move {
        let w = cx.add(Widget::new("One").size(5u32));
        Ok(outputs! { name:w.name })
    };
    let original = Stack::new("archive")
        .provide(cloud.clone())
        .state(state.clone())
        .program(program);
    let opts = options();
    original.deploy(&opts).await.unwrap();
    cloud.clear_log();
    let lock = state.lock("archive", "unit").await.unwrap();
    assert!(original.export_state(&opts).await.is_err());
    drop(lock);
    let archive = original.export_state(&opts).await.unwrap();
    let store = std::sync::Arc::new(LocalState::new(&path));
    let app = Stack::new("archive")
        .provide(cloud.clone())
        .state(store.clone())
        .program(program);
    assert!(
        app.import_state(&Options::stage("prod"), &archive)
            .await
            .is_err()
    );
    let mut invalid = archive.clone();
    invalid.format = spelter_core::ArchiveFormat::Plain(2);
    assert!(app.import_state(&opts, &invalid).await.is_err());
    assert!(app.export_state(&opts).await.unwrap().is_empty());
    app.import_state(&opts, &archive).await.unwrap();
    app.import_state(&opts, &archive).await.unwrap();
    assert_eq!(archive, app.export_state(&opts).await.unwrap());
    assert!(app.plan(&opts).await.unwrap().is_noop());
    invalid = archive.clone();
    invalid.outputs = None;
    assert!(app.import_state(&opts, &invalid).await.is_err());
    // Simulate process death after the journal is published, before outputs install.
    store
        .lock("archive", "unit")
        .await
        .unwrap()
        .put_outputs(None)
        .await
        .unwrap();
    fs::write(
        path.join("archive/unit/restore.json"),
        spelter::serde_json::to_vec(&archive).unwrap(),
    )
    .unwrap();
    assert_eq!(app.outputs(&opts).await.unwrap(), archive.outputs);
    assert_eq!(app.export_state(&opts).await.unwrap(), archive);
    assert!(!path.join("archive/unit/restore.json").exists());
    assert!(cloud.log().is_empty());
    app.destroy(&opts).await.unwrap();
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn stages_include_stacks_that_declare_only_outputs() {
    let app = Stack::new("values")
        .state(MemoryState::new())
        .program(|_| async { Ok(outputs! {me: "hello"}) });
    app.deploy(&options()).await.unwrap();
    assert_eq!(app.stages().await.unwrap(), ["unit"]);
    app.destroy(&options()).await.unwrap();
    assert!(app.stages().await.unwrap().is_empty());
}

#[tokio::test]
async fn migration_checks_both_locks_and_recovers_an_interrupted_transfer() {
    let source = MemoryState::new();
    let target = MemoryState::new();
    let app = Stack::new("move")
        .state(source.clone())
        .program(|cx| async move {
            let v = cx.action("seed", 7u32, |v: u32| async move { Ok(v) });
            Ok(outputs! { value: v })
        });
    let other = Stack::new("move").state(target.clone()).program(|_| async {
        Err::<(), _>(spelter::Error::msg("migration must never run the program"))
    });
    let opts = options();
    app.deploy(&opts).await.unwrap();
    let saved = app.export_state(&opts).await.unwrap();
    for store in [&source, &target] {
        let _lock = store.lock("move", "unit").await.unwrap();
        assert!(app.migrate_state(&opts, &target).await.is_err());
    }
    assert!(other.stages().await.unwrap().is_empty());
    target
        .lock("move", "unit")
        .await
        .unwrap()
        .put_outputs(Some(&spelter_core::Tree::from(
            spelter::serde_json::json!({"different":true}),
        )))
        .await
        .unwrap();
    assert!(app.migrate_state(&opts, &target).await.is_err());
    assert_eq!(app.export_state(&opts).await.unwrap(), saved);
    target
        .lock("move", "unit")
        .await
        .unwrap()
        .put_outputs(None)
        .await
        .unwrap();
    // Simulate process death after verification and before clearing the source.
    other.import_state(&opts, &saved).await.unwrap();
    app.migrate_state(&opts, &target).await.unwrap();
    app.migrate_state(&opts, &target).await.unwrap();
    assert!(app.stages().await.unwrap().is_empty());
    assert_eq!(other.export_state(&opts).await.unwrap(), saved);
    other.migrate_state(&opts, &source).await.unwrap();
    assert!(other.stages().await.unwrap().is_empty());
    assert_eq!(app.export_state(&opts).await.unwrap(), saved);
    assert!(app.plan(&opts).await.unwrap().is_noop());
}

#[tokio::test]
async fn forgetting_one_object_preserves_the_cloud_and_rejects_dangling_edges() {
    let cloud = Cloud::default();
    let app = Stack::new("forget")
        .provide(cloud.clone())
        .state(MemoryState::new())
        .program(|cx| async move {
            let one = cx.add(Widget::new("One"));
            cx.add(Widget::new("Two").label(&one.name));
            cx.add(Widget::new("Three").protect());
            Ok(())
        });
    let opts = options();
    app.deploy(&opts).await.unwrap();
    let before = cloud.names();
    cloud.clear_log();
    for id in ["One", "Three", "/unit"] {
        assert!(app.forget_state(&opts, id).await.is_err(), "{id}");
    }
    for id in ["Two", "Two", "One"] {
        app.forget_state(&opts, id).await.unwrap();
    }
    assert_eq!(app.resources(&opts).await.unwrap().len(), 1);
    assert_eq!(cloud.names(), before);
    assert!(cloud.log().is_empty());
}

#[tokio::test]
async fn scoped_ids_survive_deploy_restart_and_removal_without_sharing_a_file() {
    let path = std::env::temp_dir().join(format!("spelter-scoped-state-{}", std::process::id()));
    let cloud = Cloud::default();
    let app = |all| {
        Stack::new("paths")
            .provide(cloud.clone())
            .state(LocalState::new(&path))
            .program(move |cx| async move {
                cx.scope("A_").add(Widget::new("B"));
                if all {
                    cx.scope("A").add(Widget::new("_B"));
                    cx.add(Widget::new("A___B"));
                    cx.scope("A").add(Widget::new("B"));
                    cx.add(Widget::new("A__B"));
                }
                Ok(())
            })
    };
    let opts = options();
    let deployed = app(true).deploy(&opts).await.unwrap();
    let saved = app(true).export_state(&opts).await.unwrap();
    assert_eq!(
        saved.rows.keys().collect::<Vec<_>>(),
        ["A/B", "A/_B", "A_/B", "A__B", "A___B"]
    );
    assert!(app(true).plan(&opts).await.unwrap().is_noop());
    app(false).deploy(&opts).await.unwrap();
    assert_eq!(
        cloud.names(),
        [deployed.resources["A_/B"]["name"].as_str().unwrap()]
    );
    assert!(app(false).plan(&opts).await.unwrap().is_noop());
    app(false).destroy(&opts).await.unwrap();
    assert!(cloud.names().is_empty());
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn deeply_scoped_ids_survive_a_round_trip_and_a_move_to_local_state() {
    let path = std::env::temp_dir().join(format!("spelter-deep-state-{}", std::process::id()));
    let cloud = Cloud::default();
    let program = |cx: Scope| async move {
        let nested = (0..35).fold(cx, |scope, i| scope.scope(&format!("component{i}")));
        nested.add(Widget::new("Active"));
        nested.add(Widget::new("Archive"));
        Ok(())
    };
    let app = Stack::new("paths")
        .provide(cloud.clone())
        .state(MemoryState::new())
        .program(program);
    let opts = options();
    app.deploy(&opts).await.unwrap();
    let archive = app.export_state(&opts).await.unwrap();
    app.migrate_state(&opts, &LocalState::new(&path))
        .await
        .unwrap();
    let reopened = Stack::new("paths")
        .provide(cloud.clone())
        .state(LocalState::new(&path))
        .program(program);
    assert_eq!(reopened.export_state(&opts).await.unwrap(), archive);
    assert!(reopened.plan(&opts).await.unwrap().is_noop());
    reopened.destroy(&opts).await.unwrap();
    assert!(cloud.names().is_empty());
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn an_existing_ambiguous_filename_is_moved_by_its_recorded_id() {
    let path = std::env::temp_dir().join(format!("spelter-old-path-{}", std::process::id()));
    let cloud = Cloud::default();
    let original = Stack::new("paths")
        .provide(cloud.clone())
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.scope("A_").add(Widget::new("B"));
            Ok(())
        });
    let opts = options();
    let deployed = original.deploy(&opts).await.unwrap();
    let saved = original.export_state(&opts).await.unwrap();
    let files = path.join("paths/unit/resources");
    fs::create_dir_all(&files).unwrap();
    fs::write(
        files.join("A___B.json"),
        spelter::serde_json::to_vec(&saved.rows["A_/B"]).unwrap(),
    )
    .unwrap();
    let app = Stack::new("paths")
        .provide(cloud.clone())
        .state(LocalState::new(&path))
        .program(|cx| async move {
            cx.scope("A").add(Widget::new("_B"));
            cx.scope("A_").add(Widget::new("B"));
            Ok(())
        });
    let updated = app.deploy(&opts).await.unwrap();
    assert_eq!(deployed.resources["A_/B"], updated.resources["A_/B"]);
    assert_eq!(app.resources(&opts).await.unwrap().len(), 2);
    assert!(app.plan(&opts).await.unwrap().is_noop());
    app.destroy(&opts).await.unwrap();
    assert!(cloud.names().is_empty());
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn rejected_replacements_leave_the_original_stage_readable_and_lockable() {
    let path = std::env::temp_dir().join(format!("spelter-state-rejected-{}", std::process::id()));
    let stores: [Box<dyn StateStore>; 2] = [
        Box::new(LocalState::new(&path)),
        Box::new(MemoryState::new()),
    ];
    let app = Stack::new("source")
        .state(MemoryState::new())
        .program(|cx| async move {
            let v = cx.action("seed", 7u32, |v: u32| async move { Ok(v) });
            Ok(outputs! { value: v })
        });
    let opts = options();
    app.deploy(&opts).await.unwrap();
    let mut snapshot = app.export_state(&opts).await.unwrap();
    for store in stores {
        let lock = store.lock("source", "unit").await.unwrap();
        lock.restore(&snapshot).await.unwrap();
        let mut bad = snapshot.rows.clone();
        bad.insert("invalid".into(), bad["seed"].clone());
        assert!(lock.replace_rows(&bad).await.is_err());
        drop(lock);
        let _lock = store.lock("source", "unit").await.unwrap();
        assert_eq!(
            store.list("source", "unit").await.unwrap(),
            vec![snapshot.rows["seed"].clone()]
        );
        let original = snapshot.outputs.take();
        assert!(_lock.restore(&snapshot).await.is_err());
        assert_eq!(store.outputs("source", "unit").await.unwrap(), original);
        snapshot.outputs = original;
    }
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn temporary_files_and_empty_recovery_records_do_not_resurrect_stages() {
    let path =
        std::env::temp_dir().join(format!("spelter-state-interrupted-{}", std::process::id()));
    let stage = path.join("stages/unit");
    fs::create_dir_all(stage.join("resources")).unwrap();
    let abandoned = [
        "resources/Old.json.tmp",
        "outputs.json.tmp",
        "restore.json.tmp",
        "migration.json.tmp",
    ];
    for name in abandoned {
        fs::write(stage.join(name), b"incomplete").unwrap();
    }
    fs::write(stage.join("keep.tmp"), b"unrelated").unwrap();
    let store = LocalState::new(&path);
    assert!(store.stages("stages").await.unwrap().is_empty());
    let cleared = spelter::StateArchive::empty("stages", "unit");
    fs::write(stage.join("outputs.json"), b"{}").unwrap();
    fs::write(
        stage.join("restore.json"),
        spelter::serde_json::to_vec(&cleared).unwrap(),
    )
    .unwrap();
    assert!(store.stages("stages").await.unwrap().is_empty());
    let lock = store.lock("stages", "unit").await.unwrap();
    for name in abandoned {
        assert!(!stage.join(name).exists(), "{name}");
    }
    assert!(stage.join("keep.tmp").exists());
    let active = stage.join("outputs.json.tmp");
    fs::write(&active, b"active").unwrap();
    assert!(store.lock("stages", "unit").await.is_err());
    assert_eq!(fs::read(active).unwrap(), b"active");
    assert!(store.stages("stages").await.unwrap().is_empty());
    drop(lock);
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn a_store_without_migration_support_never_copies_state() {
    use spelter_core::{BoxFuture, Lock, Row, Sealed};

    struct ExportOnly(MemoryState);
    impl StateStore for ExportOnly {
        fn wrapped_key<'a>(
            &'a self,
            stack: &'a str,
            stage: &'a str,
        ) -> BoxFuture<'a, Result<Option<spelter_core::WrappedKey>>> {
            self.0.wrapped_key(stack, stage)
        }

        fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>> {
            Box::pin(
                async move { Ok(Box::new(ExportWriter(self.0.lock(stack, stage).await?)) as Lock) },
            )
        }
        fn list<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Vec<Row>>> {
            self.0.list(stack, stage)
        }
        fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
            self.0.stages(stack)
        }
        fn outputs<'a>(
            &'a self,
            stack: &'a str,
            stage: &'a str,
        ) -> BoxFuture<'a, Result<Option<Sealed>>> {
            self.0.outputs(stack, stage)
        }
    }
    struct ExportWriter(Lock);
    impl spelter_core::StateWriter for ExportWriter {
        fn put_outputs<'a>(&'a self, outputs: Option<&'a Sealed>) -> BoxFuture<'a, Result<()>> {
            self.0.put_outputs(outputs)
        }
        fn put<'a>(&'a self, row: &'a Row) -> BoxFuture<'a, Result<()>> {
            self.0.put(row)
        }
        fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
            self.0.remove(id)
        }
    }

    let app = Stack::new("source")
        .state(ExportOnly(MemoryState::new()))
        .program(|_| async { Ok(outputs! { value: 7u32 }) });
    let target = MemoryState::new();
    let opts = options();
    app.deploy(&opts).await.unwrap();
    let before = app.export_state(&opts).await.unwrap();
    assert!(app.migrate_state(&opts, &target).await.is_err());
    assert_eq!(before, app.export_state(&opts).await.unwrap());
    assert!(target.stages("source").await.unwrap().is_empty());
}

#[tokio::test]
async fn duplicate_saved_identities_must_be_resolved_before_deploy_or_transfer() {
    let path = std::env::temp_dir().join(format!("spelter-state-duplicate-{}", std::process::id()));
    let app = Stack::new("paths")
        .state(LocalState::new(&path))
        .program(|cx| async move {
            cx.action("seed", 7u32, |v: u32| async move { Ok(v) });
            Ok(())
        });
    let opts = options();
    app.deploy(&opts).await.unwrap();
    let files = path.join("paths/unit/resources");
    let duplicate = files.join("copy.json");
    fs::copy(files.join("seed.json"), &duplicate).unwrap();
    let target = MemoryState::new();
    assert!(app.plan(&opts).await.is_err());
    assert!(app.migrate_state(&opts, &target).await.is_err());
    assert!(target.stages("paths").await.unwrap().is_empty());
    assert!(files.join("seed.json").is_file());
    fs::remove_file(duplicate).unwrap();
    assert!(app.plan(&opts).await.unwrap().is_noop());
    app.destroy(&opts).await.unwrap();
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn only_an_addressable_record_can_be_forgotten_after_a_refusal() -> Result<()> {
    use spelter::serde_json::{Value, from_slice, json, to_vec};
    let root = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let app = Stack::new("paths")
        .state(LocalState::new(root.path()))
        .provide(cloud.clone())
        .program(|cx| async move {
            cx.add(Widget::new("Main").protect());
            Ok(())
        });
    let opts = options();
    app.deploy(&opts).await?;
    let path = root.path().join("paths/unit/resources/Main.json");
    let mut row: Value = from_slice(&fs::read(&path)?)?;
    row["id"] = json!("Other");
    fs::write(&path, to_vec(&row)?)?;
    for error in [
        app.plan(&opts).await.unwrap_err(),
        app.resources(&opts).await.unwrap_err(),
        app.state_protection(&opts).await.unwrap_err(),
        app.export_state(&opts).await.unwrap_err(),
        app.forget_state(&opts, "Other").await.unwrap_err(),
    ] {
        let msg = error.to_string();
        assert!(msg.contains("Main.json") && msg.contains("backup"), "{msg}");
    }
    cloud.clear_log();
    row["id"] = json!("Main");
    row["current"]["provider"] = json!("bad/name");
    fs::write(&path, to_vec(&row)?)?;
    let msg = app.plan(&opts).await.unwrap_err().to_string();
    assert!(
        msg.contains("invalid provider name") && msg.contains("state delete Main"),
        "{msg}"
    );
    assert_eq!(app.resources(&opts).await?.len(), 1);
    assert_eq!(app.export_state(&opts).await?.rows.len(), 1);
    app.forget_state(&opts, "Main").await?;
    assert!(app.resources(&opts).await?.is_empty());
    assert!(cloud.log().is_empty());
    Ok(())
}
