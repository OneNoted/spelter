use spelter::{MemoryState, Options, Stack, StateStore, outputs};
use spelter_postgres::{Config, NoTls, PostgresState};

#[tokio::test]
#[ignore = "scripts/check postgres"]
async fn separate_sessions_exclude_other_writers_and_restore_the_same_deployment() {
    let socket = std::env::var_os("SPELTER_TEST_PG_SOCKET")
        .expect("scripts/check postgres supplies a private socket");
    let mut config = Config::new();
    config.host_path(socket).dbname("postgres");
    let (a, b) = tokio::try_join!(
        PostgresState::connect(config.clone(), NoTls),
        PostgresState::connect(config, NoTls)
    )
    .unwrap();
    let stack = format!("test-{}", std::process::id());
    let lock = a.lock(&stack, "test").await.unwrap();
    assert!(b.lock(&stack, "test").await.is_err());
    let other = b.lock(&stack, "other").await.unwrap();
    assert!(
        b.remove(other.token(), &stack, "test", "Action")
            .await
            .is_err()
    );
    drop(other);
    let stale = lock.token().to_owned();
    drop(lock);
    let options = Options::stage("test");
    let program = |cx: spelter::Scope| async move {
        let result = cx.action("Once", 42u32, |value: u32| async move { Ok(value + 1) });
        Ok(outputs! {result:result})
    };
    let initial = Stack::new(&stack)
        .state(MemoryState::new())
        .program(program);
    initial.deploy(&options).await.unwrap();
    let archive = initial.export_state(&options).await.unwrap();
    let first = Stack::new(&stack).state(a.clone()).program(program);
    let second = Stack::new(&stack).state(b.clone()).program(program);
    first.import_state(&options, &archive).await.unwrap();
    assert_eq!(second.export_state(&options).await.unwrap(), archive);
    assert!(second.plan(&options).await.unwrap().is_noop());
    assert_eq!(second.stages().await.unwrap(), ["test"]);
    let lock = a.lock(&stack, "test").await.unwrap();
    assert_eq!(
        a.remove(&stale, &stack, "test", "Once")
            .await
            .unwrap_err()
            .kind(),
        spelter_core::ErrorKind::Conflict
    );
    let mut bad = archive.rows.clone();
    bad.insert("invalid".into(), bad["Once"].clone());
    assert!(
        a.replace_rows(lock.token(), &stack, "test", &bad)
            .await
            .is_err()
    );
    assert_eq!(b.list(&stack, "test").await.unwrap().len(), 1);
    drop(lock);
    second.destroy(&options).await.unwrap();
    assert!(first.stages().await.unwrap().is_empty());
}
