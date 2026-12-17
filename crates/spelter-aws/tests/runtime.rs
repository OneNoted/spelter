use serde_json::json;
use spelter_aws::lambda::testing::LocalLambda;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

async fn request(runtime: &LocalLambda, method: &str, path: &str, body: &str) -> String {
    let (_, address) = runtime
        .env("Test", "dev")
        .into_iter()
        .find(|(key, _)| key == "AWS_LAMBDA_RUNTIME_API")
        .unwrap();
    let mut socket = TcpStream::connect(&address).await.unwrap();
    let message = format!(
        "{method} /2018-06-01/runtime/{path} HTTP/1.1\r\nHost: {address}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(message.as_bytes()).await.unwrap();
    let mut data = String::new();
    socket.read_to_string(&mut data).await.unwrap();
    data
}

fn header<'a>(response: &'a str, name: &str) -> &'a str {
    response
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
        .unwrap_or_else(|| panic!("missing {name} in {response}"))
}

async fn answer(runtime: &LocalLambda, poll: &str, body: &str) -> String {
    let id = header(poll, "lambda-runtime-aws-request-id");
    request(runtime, "POST", &format!("invocation/{id}/response"), body).await
}

#[tokio::test]
async fn a_cancelled_call_never_reaches_a_cold_function() {
    let runtime = LocalLambda::start().await.unwrap();
    assert!(
        timeout(
            Duration::from_millis(5),
            runtime.invoke(&json!("cancelled"))
        )
        .await
        .is_err()
    );
    let payload = json!("next");
    let exchange = async {
        let response = request(&runtime, "GET", "invocation/next", "").await;
        assert!(response.ends_with(r#""next""#), "{response}");
        answer(&runtime, &response, "42").await;
    };
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(runtime.invoke(&payload), exchange)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), json!(42));
}

#[tokio::test]
async fn a_failed_initialization_wakes_waiters_and_rejects_later_calls() {
    let runtime = LocalLambda::start().await.unwrap();
    request(&runtime, "POST", "init/error", "could not load bindings").await;
    assert!(
        timeout(Duration::from_secs(2), runtime.ready())
            .await
            .unwrap()
            .is_err()
    );
    assert!(
        timeout(Duration::from_secs(2), runtime.invoke(&json!(null)))
            .await
            .unwrap()
            .is_err()
    );
}

/// A second poll is a second execution environment. It waits for an
/// invocation of its own and never gets one that is outstanding.
#[tokio::test]
async fn a_second_poll_cannot_steal_an_outstanding_reply() {
    let runtime = LocalLambda::start().await.unwrap();
    let other = request(&runtime, "GET", "invocation/next", "");
    tokio::pin!(other);
    timeout(Duration::from_secs(3), async {
        let exchange = async {
            let first = request(&runtime, "GET", "invocation/next", "").await;
            assert!(first.ends_with('1'), "{first}");
            assert!(
                timeout(Duration::from_millis(300), &mut other)
                    .await
                    .is_err(),
                "a second poll got an invocation while only one was sent"
            );
            let reply = answer(&runtime, &first, "42").await;
            assert!(reply.starts_with("HTTP/1.1 202"), "{reply}");
        };
        let first = json!(1);
        let (reply, ()) = tokio::join!(runtime.invoke(&first), exchange);
        assert_eq!(reply.unwrap(), json!(42));
        // The waiting environment gets the next invocation, not the first.
        let exchange = async {
            let next = (&mut other).await;
            assert!(next.ends_with('2'), "{next}");
            answer(&runtime, &next, "43").await;
        };
        let second = json!(2);
        let (reply, ()) = tokio::join!(runtime.invoke(&second), exchange);
        assert_eq!(reply.unwrap(), json!(43));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_expired_invocation_cannot_receive_the_next_reply() {
    let budget = Duration::from_millis(500);
    let runtime = LocalLambda::start_with_timeout(budget).await.unwrap();
    let payload = json!("first");
    let started = std::time::UNIX_EPOCH.elapsed().unwrap();
    let (result, first) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            runtime.invoke(&payload),
            request(&runtime, "GET", "invocation/next", "")
        )
    })
    .await
    .unwrap();
    let deadline: u128 = header(&first, "lambda-runtime-deadline-ms")
        .parse()
        .unwrap();
    assert!(deadline >= (started + budget).as_millis());
    assert!(deadline <= std::time::UNIX_EPOCH.elapsed().unwrap().as_millis());
    assert!(result.unwrap_err().to_string().contains("timed out"));

    let exchange = async {
        let next = request(&runtime, "GET", "invocation/next", "").await;
        assert!(next.ends_with(r#""second""#), "{next}");
        let stale = answer(&runtime, &first, "1").await;
        assert!(stale.starts_with("HTTP/1.1 404"), "{stale}");
        answer(&runtime, &next, "2").await;
    };
    let second = json!("second");
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(runtime.invoke(&second), exchange)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), json!(2));
}
