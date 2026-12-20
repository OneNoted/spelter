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

#[tokio::test]
#[ignore = "scripts/check postgres"]
async fn rotation_rolls_back_after_each_postgres_write() {
    use spelter::{LocalKey, Secret};

    let mut config = Config::new();
    config
        .host_path(std::env::var_os("SPELTER_TEST_PG_SOCKET").unwrap())
        .dbname("postgres");
    let (control, connection) = config.connect(NoTls).await.unwrap();
    tokio::spawn(connection);
    let store = PostgresState::connect(config, NoTls).await.unwrap();
    let app = |key| {
        Stack::new("rotation")
            .state(store.clone())
            .state_key(Secret::new([key; 32]))
            .program(|cx| async move {
                let value = cx.action("Once", 42u32, |value: u32| async move { Ok(value + 1) });
                Ok(outputs! { value: value, token: Secret::new("postgres-canary".to_string()) })
            })
    };
    let options = Options::stage("test");
    app(1).deploy(&options).await.unwrap();
    let before = app(1).export_state(&options).await.unwrap();
    control
        .batch_execute(
            "CREATE FUNCTION interrupt_rotation() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF coalesce(NEW.stack, OLD.stack) = 'rotation' AND
                   TG_OP || '/' || coalesce(NEW.id, OLD.id) = TG_ARGV[0] THEN
                    RAISE EXCEPTION 'interrupted rotation';
                END IF;
                RETURN NULL;
            END $$;",
        )
        .await
        .unwrap();
    for point in [
        "UPDATE/$key",
        "DELETE/$key",
        "DELETE/",
        "DELETE/Once",
        "INSERT/$key",
        "INSERT/",
        "INSERT/Once",
    ] {
        control
            .batch_execute(&format!(
                "CREATE TRIGGER interrupt AFTER INSERT OR UPDATE OR DELETE ON spelter_state
                 FOR EACH ROW EXECUTE FUNCTION interrupt_rotation('{point}');"
            ))
            .await
            .unwrap();
        let result = if point == "UPDATE/$key" {
            app(1).rewrap_state(&options, &LocalKey::raw([2; 32])).await
        } else {
            app(1).rotate_state_key(&options).await
        };
        control
            .batch_execute("DROP TRIGGER interrupt ON spelter_state")
            .await
            .unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("interrupted rotation"),
            "{point}"
        );
        assert_eq!(
            app(1).export_state(&options).await.unwrap(),
            before,
            "{point}"
        );
    }
    app(1)
        .rewrap_state(&options, &LocalKey::raw([2; 32]))
        .await
        .unwrap();
    let rewrapped = app(2).export_state(&options).await.unwrap();
    assert_eq!(rewrapped.rows, before.rows);
    assert_eq!(rewrapped.outputs, before.outputs);
    assert_ne!(rewrapped.key, before.key);
    app(2).rotate_state_key(&options).await.unwrap();
    let after = app(2).export_state(&options).await.unwrap();
    assert_ne!(after.outputs, before.outputs);
    assert_ne!(after.key, rewrapped.key);
    assert!(!format!("{after:?}").contains("postgres-canary"));
    assert!(app(2).plan(&options).await.unwrap().is_noop());
}

#[tokio::test]
#[ignore = "scripts/check postgres"]
async fn postgres_requires_a_versioned_key_even_without_resources() {
    let mut config = Config::new();
    config
        .host_path(std::env::var_os("SPELTER_TEST_PG_SOCKET").unwrap())
        .dbname("postgres");
    let (control, connection) = config.connect(NoTls).await.unwrap();
    tokio::spawn(connection);
    let store = PostgresState::connect(config, NoTls).await.unwrap();
    let app = Stack::new("marker")
        .state(store.clone())
        .state_key(spelter::Secret::new([2; 32]))
        .program(|_| async { Ok(()) });
    let opts = Options::stage("test");
    app.deploy(&opts).await.unwrap();
    let row = control
        .query_one(
            "SELECT payload FROM spelter_state WHERE stack='marker' AND stage='test' AND id='$key'",
            &[],
        )
        .await
        .unwrap();
    assert!(
        row.try_get::<_, tokio_postgres::types::Json<spelter::WrappedKey>>(0)
            .is_err()
    );
    for sql in [
        "UPDATE spelter_state SET payload=jsonb_set(payload::jsonb,'{0}','1')::json WHERE stack='marker' AND id='$key'",
        "UPDATE spelter_state SET payload=payload->1 WHERE stack='marker' AND id='$key'",
    ] {
        control.execute(sql, &[]).await.unwrap();
        assert!(
            app.plan(&opts)
                .await
                .unwrap_err()
                .to_string()
                .contains("stage key format")
        );
    }
}

#[tokio::test]
#[ignore = "scripts/check postgres"]
async fn values_come_back_as_written_also_in_a_table_from_an_earlier_release() {
    let mut config = Config::new();
    config
        .host_path(std::env::var_os("SPELTER_TEST_PG_SOCKET").unwrap())
        .dbname("postgres");
    let (control, connection) = config.connect(NoTls).await.unwrap();
    tokio::spawn(connection);
    control
        .batch_execute(
            "DROP SCHEMA IF EXISTS earlier CASCADE; CREATE SCHEMA earlier;
            CREATE TABLE earlier.spelter_state (
                stack text NOT NULL, stage text NOT NULL, id text NOT NULL,
                payload jsonb NOT NULL, PRIMARY KEY(stack,stage,id)
            );",
        )
        .await
        .unwrap();
    config.options("-c search_path=earlier");
    let store = PostgresState::connect(config, NoTls).await.unwrap();
    let options = Options::stage("test");
    for number in [1.0e16, -0.0, 1.0e-7] {
        let app = Stack::new("values")
            .state(store.clone())
            .program(move |cx| async move {
                let number = cx.action("Once", number, |number: f64| async move { Ok(number) });
                Ok(outputs! { number: number, text: "a\0b" })
            });
        app.deploy(&options).await.unwrap();
        assert!(app.plan(&options).await.unwrap().is_noop(), "{number:?}");
    }
}

#[tokio::test]
#[ignore = "scripts/check postgres"]
async fn a_postgres_write_held_back_runs_before_the_next_one() {
    use std::time::Duration;
    let mut config = Config::new();
    config
        .host_path(std::env::var_os("SPELTER_TEST_PG_SOCKET").unwrap())
        .dbname("postgres");
    let store = PostgresState::connect(config.clone(), NoTls).await.unwrap();
    let value = |n: u64| spelter_core::Tree::from(format!("v{n}"));
    for disconnected in [false, true] {
        let stack = format!("held-{}-{disconnected}", std::process::id());
        let guard = store.lock(&stack, "test").await.unwrap();
        guard.put_outputs(Some(&value(1))).await.unwrap();
        let (mut control, connection) = config.connect(NoTls).await.unwrap();
        tokio::spawn(connection);
        let hold = control.transaction().await.unwrap();
        hold.execute(
            "SELECT 1 FROM spelter_state WHERE stack=$1 AND stage='test' AND id='' FOR UPDATE",
            &[&stack],
        )
        .await
        .unwrap();
        let wait = Duration::from_millis(300);
        let dropped = value(2);
        assert!(
            tokio::time::timeout(wait, guard.put_outputs(Some(&dropped)))
                .await
                .is_err()
        );
        let next = value(3);
        let later = guard.put_outputs(Some(&next));
        tokio::pin!(later);
        assert!(tokio::time::timeout(wait, &mut later).await.is_err());
        if disconnected {
            disconnect(&config, &stack, "test").await;
            assert!(later.await.is_err());
            hold.rollback().await.unwrap();
            assert_eq!(store.outputs(&stack, "test").await.unwrap(), Some(value(1)));
            let lock = store.lock(&stack, "test").await.unwrap();
            lock.put_outputs(Some(&value(4))).await.unwrap();
            assert_eq!(store.outputs(&stack, "test").await.unwrap(), Some(value(4)));
        } else {
            hold.commit().await.unwrap();
            later.await.unwrap();
            assert_eq!(store.outputs(&stack, "test").await.unwrap(), Some(value(3)));
        }
    }
}
