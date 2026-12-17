use spelter::{MemoryState, Options, Stack, StateStore, outputs};
use spelter_postgres::{Config, NoTls, PostgresState};

#[tokio::test]
#[ignore = "scripts/check postgres"]
async fn separate_sessions_exclude_other_writers_and_restore_the_same_deployment() {
    let socket = std::env::var_os("SPELTER_TEST_PG_SOCKET")
        .expect("scripts/check postgres supplies a private socket");
    let mut config = Config::new();
    config.host_path(socket).dbname("postgres");
    let control = config.clone();
    let (a, b) = tokio::try_join!(
        PostgresState::connect(config.clone(), NoTls),
        PostgresState::connect(config, NoTls)
    )
    .unwrap();
    let stack = format!("test-{}", std::process::id());
    let lock = a.lock(&stack, "test").await.unwrap();
    assert!(b.lock(&stack, "test").await.is_err());
    let other = b.lock(&stack, "other").await.unwrap();
    // A writer cannot address another stage, even through an archive.
    assert!(
        other
            .restore(&spelter::StateArchive::empty(&stack, "test"))
            .await
            .is_err()
    );
    drop(other);
    let stale = lock;
    disconnect(&control, &stack, "test").await;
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
        stale.remove("Once").await.unwrap_err().kind(),
        spelter_core::ErrorKind::Conflict
    );
    let mut bad = archive.rows.clone();
    bad.insert("invalid".into(), bad["Once"].clone());
    assert!(lock.replace_rows(&bad).await.is_err());
    assert_eq!(b.list(&stack, "test").await.unwrap().len(), 1);
    drop(lock);
    second.destroy(&options).await.unwrap();
    assert!(first.stages().await.unwrap().is_empty());
}

// End only the session holding this test's advisory lock on the private server.
async fn disconnect(config: &Config, stack: &str, stage: &str) {
    let (control, connection) = config.connect(NoTls).await.unwrap();
    tokio::spawn(connection);
    let result = control
        .query_one(
            "SELECT pg_terminate_backend(pid, 5000) FROM pg_locks
         WHERE locktype='advisory' AND granted AND objsubid=1
           AND (classid::bigint << 32 | objid::bigint) = hashtextextended($1, 0)",
            &[&format!("spelter/{stack}/{stage}")],
        )
        .await
        .unwrap();
    assert!(result.get::<_, bool>(0));
}

#[path = "../../spelter-core/src/state/fencing.rs"]
mod fencing;

#[tokio::test]
#[ignore = "scripts/check postgres"]
async fn writes_fail_after_losing_the_advisory_lock() {
    let mut config = Config::new();
    config
        .host_path(std::env::var_os("SPELTER_TEST_PG_SOCKET").unwrap())
        .dbname("postgres");
    let store = PostgresState::connect(config.clone(), NoTls).await.unwrap();
    let stack = format!("fencing-{}", std::process::id());
    fencing::check(&store, &stack, "test", disconnect(&config, &stack, "test")).await;
}
