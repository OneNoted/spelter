use spelter_cloudflare::worker::StatusCode;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

use super::super::live;
use super::*;

const URL: &str = "https://sqs.eu-north-1.amazonaws.com/123456789012/jobs";

async fn amazon(status: u16, body: &str) -> (MockServer, aws_sdk_sqs::Client) {
    let server = MockServer::start().await;
    let answer = ResponseTemplate::new(status).set_body_raw(body, "application/x-amz-json-1.0");
    Mock::given(any()).respond_with(answer).mount(&server).await;
    let config = aws_sdk_sqs::Config::builder()
        .behavior_version(aws_sdk_sqs::config::BehaviorVersion::latest())
        .region(aws_sdk_sqs::config::Region::new("eu-north-1"))
        .credentials_provider(aws_credential_types::Credentials::for_tests())
        .retry_config(aws_sdk_sqs::config::retry::RetryConfig::disabled())
        .endpoint_url(server.uri())
        .build();
    (server, aws_sdk_sqs::Client::from_conf(config))
}

const SENT: &str = r#"{"MessageId":"m1","MD5OfMessageBody":"5d41402abc4b2a76b9719d911017c592"}"#;

#[tokio::test]
async fn a_worker_sends_what_amazons_client_sends() {
    let (server, client) = amazon(200, SENT).await;
    let _ = live::send(&client, URL, "hello").await;
    let theirs = server.received_requests().await.unwrap().pop().unwrap();
    let mine = sending("eu-north-1", URL, "hello").unwrap();
    assert_eq!(mine.uri(), "https://sqs.eu-north-1.amazonaws.com/");
    assert_eq!((mine.method(), "/"), (&theirs.method, theirs.url.path()));
    for name in ["content-type", "x-amz-target"] {
        assert_eq!(mine.headers()[name], theirs.headers[name], "{name}");
    }
    let hash = mine.headers()["x-amz-content-sha256"].clone();
    let body = mine.into_inner().into_body().bytes().await.unwrap();
    let json = |body: &[u8]| serde_json::from_slice::<serde_json::Value>(body).unwrap();
    assert_eq!(json(&body), json(&theirs.body));
    assert_eq!(
        hashed(http::Request::new(()), b"").headers()["x-amz-content-sha256"],
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hashed(http::Request::new(()), &body).headers()["x-amz-content-sha256"],
        hash
    );
}

#[tokio::test]
async fn a_worker_reads_an_answer_as_amazons_client_does() {
    let error = |kind: &str| format!(r#"{{"__type":"com.amazonaws.sqs#{kind}","message":"no"}}"#);
    for (status, body) in [
        (200, SENT.to_owned()),
        (400, error("QueueDoesNotExist")),
        (400, error("InvalidMessageContents")),
        (
            400,
            r#"{"__type":"com.amazon.coral.service#AccessDeniedException","message":"no"}"#
                .to_owned(),
        ),
        (403, error("AccessDeniedException")),
        (500, error("InternalFailure")),
        (503, error("ServiceUnavailable")),
    ] {
        let (_server, client) = amazon(status, &body).await;
        let said = |result: Result<String>| result.map_err(|e| (e.kind(), e.to_string()));
        let theirs = live::send(&client, URL, "hello").await;
        let status = StatusCode::from_u16(status).unwrap();
        let mine = sent(Response::new(status, body.clone())).await;
        assert_eq!(said(mine), said(theirs), "{body}");
    }
}
