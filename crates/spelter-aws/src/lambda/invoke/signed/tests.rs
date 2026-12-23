use spelter_cloudflare::worker::StatusCode;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

use super::super::live;
use super::*;

const ARN: &str = "arn:aws:lambda:eu-north-1:123456789012:function:resize-a_b:live";

async fn amazon(
    status: u16,
    headers: &[(&str, &str)],
    body: &str,
) -> (MockServer, aws_sdk_lambda::Client) {
    let server = MockServer::start().await;
    let mut answer = ResponseTemplate::new(status).set_body_raw(body, "application/json");
    for (name, value) in headers {
        answer = answer.insert_header(*name, *value);
    }
    Mock::given(any()).respond_with(answer).mount(&server).await;
    let config = aws_sdk_lambda::Config::builder()
        .behavior_version(aws_sdk_lambda::config::BehaviorVersion::latest())
        .region(aws_sdk_lambda::config::Region::new("eu-north-1"))
        .credentials_provider(aws_credential_types::Credentials::for_tests())
        .retry_config(aws_sdk_lambda::config::retry::RetryConfig::disabled())
        .endpoint_url(server.uri())
        .build();
    (server, aws_sdk_lambda::Client::from_conf(config))
}

#[tokio::test]
async fn a_worker_calls_what_amazons_client_calls() {
    let (server, client) = amazon(200, &[], "1").await;
    let event = br#"{"key":"cat.jpg"}"#.to_vec();
    live::call(&client, ARN, event.clone()).await.unwrap();
    let theirs = server.received_requests().await.unwrap().pop().unwrap();
    let mine = calling("eu-north-1", ARN, event.clone());
    assert_eq!(mine.uri().host(), Some("lambda.eu-north-1.amazonaws.com"));
    assert_eq!(
        (mine.method(), mine.path()),
        (&theirs.method, theirs.url.path())
    );
    assert_eq!(
        mine.headers()["content-type"],
        theirs.headers["content-type"]
    );
    let body = mine.into_inner().into_body().bytes().await.unwrap();
    assert_eq!(
        (body.as_ref(), theirs.body.as_slice()),
        (&event[..], &event[..])
    );
}

#[tokio::test]
async fn a_worker_reads_an_answer_as_amazons_client_does() {
    let kinds = [
        (429, "TooManyRequestsException"),
        (413, "RequestTooLargeException"),
        (502, "InvalidRuntimeException"),
        (404, "ResourceNotFoundException"),
        (403, "AccessDeniedException"),
        (500, "ServiceException"),
    ];
    let mut cases = vec![
        (200, Vec::new(), "12".to_owned()),
        (
            200,
            vec![("x-amz-function-error", "Unhandled")],
            r#"{"errorType":"NotFound","errorMessage":"no"}"#.to_owned(),
        ),
    ];
    for (status, kind) in kinds {
        for body in [r#"{"Message":"no"}"#, r#"{"message":"no"}"#] {
            cases.push((status, vec![("x-amzn-errortype", kind)], body.to_owned()));
        }
    }
    for (status, headers, body) in cases {
        let (_server, client) = amazon(status, &headers, &body).await;
        let theirs = live::call(&client, ARN, Vec::new()).await;
        let mut response = Response::new(StatusCode::from_u16(status).unwrap(), body.clone());
        for (name, value) in &headers {
            let name = header::HeaderName::from_bytes(name.as_bytes()).unwrap();
            response.headers_mut().insert(name, value.parse().unwrap());
        }
        let mine = answered(response).await;
        assert_eq!(
            format!("{mine:?}"),
            format!("{theirs:?}"),
            "{status} {headers:?} {body}"
        );
    }
}
