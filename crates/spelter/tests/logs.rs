mod common;
use common::{Cloud, Widget, app, options};
use spelter::futures::TryStreamExt;
use spelter::{LogLine, LogQuery, MemoryState, StateStore};
use std::time::{Duration, SystemTime};

fn when(n: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(n)
}

async fn setup() -> (Cloud, MemoryState, spelter::App) {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let service = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("One").name("first"));
        cx.scope("App").add(Widget::new("Two").name("second"));
        Ok(())
    });
    service.deploy(&options()).await.unwrap();
    let line = |n| LogLine {
        timestamp: when(n),
        source: None,
        message: n.to_string(),
    };
    cloud.0.lock().unwrap().messages.extend([
        ("first".into(), vec![line(8), line(1), line(5), line(5)]),
        ("second".into(), vec![line(6), line(2), line(3)]),
    ]);
    cloud.clear_log();
    let host = app(&cloud, &state, |_| async {
        panic!("logs evaluated the program");
        #[allow(unreachable_code)]
        Ok(())
    });
    (cloud, state, host)
}

#[tokio::test]
async fn history_preserves_ties_and_takes_the_last_n_across_sources() {
    let (cloud, _, host) = setup().await;
    let entries: Vec<_> = host
        .logs(
            &options(),
            LogQuery {
                limit: Some(4),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.id.as_str(), e.message.as_str()))
            .collect::<Vec<_>>(),
        [("One", "5"), ("One", "5"), ("App/Two", "6"), ("One", "8")]
    );
    let messages: Vec<_> = host
        .logs(
            &options().include("Two"),
            LogQuery {
                since: Some(when(3)),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        messages.iter().map(|e| e.timestamp).collect::<Vec<_>>(),
        [when(3), when(6)]
    );
    assert!(cloud.log().is_empty());
}

#[tokio::test]
async fn tail_is_lazy_and_limit_stops_polling() {
    let (cloud, _, host) = setup().await;
    let query = LogQuery {
        tail: true,
        limit: Some(1),
        since: Some(when(2)),
    };
    let stream = host.logs(&options().include("App/*"), query).await.unwrap();
    assert!(cloud.0.lock().unwrap().readers.is_empty());
    let messages: Vec<_> = stream.try_collect().await.unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, "App/Two");
    assert_eq!(cloud.0.lock().unwrap().readers, ["second"]);
}

#[tokio::test]
async fn rejected_log_requests_open_no_streams_or_run_the_declaration() {
    let (cloud, state, host) = setup().await;
    assert!(
        host.logs(&options().include("Removed"), LogQuery::default())
            .await
            .is_err()
    );
    assert!(
        host.logs(
            &options(),
            LogQuery {
                limit: Some(0),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
    let row = host
        .resources(&options().include("One"))
        .await
        .unwrap()
        .pop()
        .unwrap();
    let pending = spelter_core::step(
        Some(&row),
        spelter_core::Transition::Update {
            protect: row.protect(),
            upstream: vec![],
        },
    )
    .unwrap()
    .unwrap();
    state
        .put(
            state.lock("test", "unit").await.unwrap().token(),
            "test",
            "unit",
            &pending,
        )
        .await
        .unwrap();
    assert!(host.logs(&options(), LogQuery::default()).await.is_err());
    state
        .put(
            state.lock("test", "unit").await.unwrap().token(),
            "test",
            "unit",
            &row,
        )
        .await
        .unwrap();
    cloud.0.lock().unwrap().destination = Some("different".into());
    assert!(host.logs(&options(), LogQuery::default()).await.is_err());
    cloud.0.lock().unwrap().destination = None;
    cloud.insert_foreign("first");
    assert!(host.logs(&options(), LogQuery::default()).await.is_err());
    assert!(cloud.0.lock().unwrap().readers.is_empty());
    assert!(cloud.log().is_empty());
}
