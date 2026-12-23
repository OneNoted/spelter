use std::sync::{Arc, Mutex};

use spelter::ErrorKind;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

use super::super::live;
use super::*;

type Sent = (String, String, Vec<(String, String)>, Vec<u8>);

struct Amazon {
    client: aws_sdk_s3::Client,
    answer: Arc<Mutex<(u16, String)>>,
    server: MockServer,
}

const WATCHED: [&str; 5] = [
    "range",
    "if-match",
    "if-none-match",
    "content-type",
    "cache-control",
];

impl Amazon {
    async fn new() -> Self {
        let server = MockServer::start().await;
        let answer = Arc::new(Mutex::new((200, String::new())));
        let given = answer.clone();
        let respond = move |_: &wiremock::Request| {
            let (status, body) = given.lock().unwrap().clone();
            ResponseTemplate::new(status).set_body_raw(body, "application/xml")
        };
        Mock::given(any())
            .respond_with(respond)
            .mount(&server)
            .await;
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("eu-north-1"))
            .credentials_provider(aws_credential_types::Credentials::for_tests())
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled())
            .request_checksum_calculation(
                aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired,
            )
            .endpoint_url(server.uri())
            .force_path_style(true)
            .build();
        Amazon {
            client: aws_sdk_s3::Client::from_conf(config),
            answer,
            server,
        }
    }

    fn answers(&self, status: u16, body: &str) {
        *self.answer.lock().unwrap() = (status, body.to_owned());
    }

    async fn sent(&self) -> Sent {
        let request = self
            .server
            .received_requests()
            .await
            .unwrap()
            .pop()
            .unwrap();
        let path = request.url.path().strip_prefix("/photos").unwrap();
        let query = request.url.query().unwrap_or_default().split('&');
        let query = query.filter(|part| !part.is_empty() && !part.starts_with("x-id="));
        described(
            request.method.as_str(),
            path,
            query,
            &request.headers,
            request.body.clone(),
        )
    }
}

fn described<'a>(
    method: &str,
    path: &str,
    query: impl Iterator<Item = &'a str>,
    headers: &header::HeaderMap,
    body: Vec<u8>,
) -> Sent {
    let mut query = Vec::from_iter(query);
    query.sort_unstable();
    let mut said: Vec<_> = headers
        .iter()
        .filter(|(name, _)| {
            WATCHED.contains(&name.as_str()) || name.as_str().starts_with("x-amz-meta-")
        })
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect();
    said.sort();
    let to = format!("{path}?{}", query.join("&"));
    (method.to_owned(), to, said, body)
}

async fn mine(request: Request) -> Sent {
    let uri = request.uri().clone();
    assert_eq!(uri.scheme_str(), Some("https"));
    assert_eq!(uri.host(), Some("photos.s3.eu-north-1.amazonaws.com"));
    let (method, headers) = (request.method().clone(), request.headers().clone());
    let body = request
        .into_inner()
        .into_body()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    let query = uri.query().unwrap_or_default().split('&');
    let query = query.filter(|part| !part.is_empty());
    described(method.as_str(), uri.path(), query, &headers, body)
}

fn answer(status: u16, body: &str) -> Response {
    let status = spelter_cloudflare::worker::StatusCode::from_u16(status).unwrap();
    Response::new(status, body.to_owned())
}

const KEYS: [&str; 9] = [
    "cat.jpg",
    "a b+c%d.txt",
    "é/ü ñ.txt",
    "a//b",
    "/first",
    "last/",
    "(it's)*!~-_.,;:@&=$#?[]{}|\\^`\"<>",
    "...",
    "a\u{1}\nb",
];

#[tokio::test]
async fn a_worker_asks_s3_for_what_amazons_client_asks_for() {
    let amazon = Amazon::new().await;
    for key in KEYS {
        let read = || Read {
            version: Some("v/1+2=".to_owned()),
            range: Some("bytes=0-9".to_owned()),
            if_match: Some("\"tag\"".to_owned()),
            if_none_match: Some("W/\"other\"".to_owned()),
        };
        live::read(&amazon.client, "photos", key, read())
            .await
            .unwrap();
        let request = reading("eu-north-1", "photos", key, read()).unwrap();
        assert_eq!(mine(request).await, amazon.sent().await, "{key:?}");

        for full in [true, false] {
            let write = || match full {
                true => Write {
                    body: b"bytes".to_vec(),
                    content_type: Some("text/plain; charset=utf-8".to_owned()),
                    cache_control: Some("max-age=60".to_owned()),
                    metadata: [("Taken-By".to_owned(), "me".to_owned())].into(),
                },
                false => Write::default(),
            };
            live::put(&amazon.client, "photos", key, write())
                .await
                .unwrap();
            let request = writing("eu-north-1", "photos", key, write()).unwrap();
            assert_eq!(mine(request).await, amazon.sent().await, "{key:?}");
        }

        live::delete(&amazon.client, "photos", key).await.unwrap();
        let request = Request::delete(&object("eu-north-1", "photos", key).unwrap());
        assert_eq!(mine(request).await, amazon.sent().await, "{key:?}");

        amazon.answers(200, "<ListBucketResult></ListBucketResult>");
        live::keys(&amazon.client, "photos", key).await.unwrap();
        let mut asked = mine(listing("eu-north-1", "photos", key, None)).await;
        asked.1 = asked.1.replacen("/?", "?", 1);
        let mut theirs = amazon.sent().await;
        theirs.1 = theirs.1.replacen("/?", "?", 1);
        assert_eq!(asked, theirs, "{key:?}");
    }
}

#[tokio::test]
async fn a_worker_reads_an_answer_as_amazons_client_does() {
    let amazon = Amazon::new().await;
    let error = |code: &str| {
        format!(
            "<?xml version=\"1.0\"?>\n<Error><Code>{code}</Code><Message>It &quot;is&quot; &lt;so&gt; &amp;amp;</Message><RequestId>1</RequestId></Error>"
        )
    };
    let said = |result: Result<Option<Vec<u8>>>| result.map_err(|e| (e.kind(), e.to_string()));
    for (status, body) in [
        (200, "held".to_owned()),
        (200, String::new()),
        (206, "he".to_owned()),
        (304, String::new()),
        (404, error("NoSuchKey")),
        (404, error("NoSuchVersion")),
        (404, error("NoSuchBucket")),
        (403, error("AccessDenied")),
        (400, error("InvalidArgument")),
        (405, error("MethodNotAllowed")),
        (412, error("PreconditionFailed")),
        (416, error("InvalidRange")),
        (503, error("SlowDown")),
        (500, error("InternalError")),
    ] {
        amazon.answers(status, &body);
        let theirs = live::read(&amazon.client, "photos", "k", Read::default()).await;
        let mine = was_read(answer(status, &body)).await;
        assert_eq!(said(mine), said(theirs), "{status} {body}");
        if status >= 400 {
            let theirs = live::put(&amazon.client, "photos", "k", Write::default()).await;
            let mine = done(answer(status, &body)).await.map(drop);
            let said = |result: Result<()>| result.map_err(|e| (e.kind(), e.to_string()));
            assert_eq!(said(mine), said(theirs), "{status} {body}");
        }
    }
    let nothing = done(answer(502, "<html>")).await.unwrap_err();
    assert_eq!(nothing.kind(), ErrorKind::NotReady);
    assert_eq!(nothing.to_string(), "S3 answered 502 Bad Gateway");
}

#[test]
fn a_listing_goes_on_until_s3_names_no_next_page() {
    let page = "<ListBucketResult xmlns=\"x\"><Prefix>a</Prefix><Contents><Key>a+b%2B%01</Key><Size>1</Size></Contents><Contents><Key>%C3%A9</Key></Contents><IsTruncated>true</IsTruncated><NextContinuationToken>1/a+b==</NextContinuationToken></ListBucketResult>";
    let mut keys = Vec::new();
    let next = listed(page, &mut keys).unwrap();
    assert_eq!(keys, ["a b+\u{1}", "é"]);
    let request = listing("eu-north-1", "photos", "a/", next.as_deref());
    assert_eq!(
        request.uri().query(),
        Some("list-type=2&encoding-type=url&prefix=a%2F&continuation-token=1%2Fa%2Bb%3D%3D")
    );
    assert_eq!(listed("<ListBucketResult/>", &mut keys).unwrap(), None);
    assert_eq!(keys.len(), 2);
    assert!(listed("<html>", &mut keys).is_err());
}

#[test]
fn a_key_that_a_url_would_fold_is_refused() {
    for key in ["..", "a/../b", "./a", "a/.", "a/./b"] {
        let refused = object("eu-north-1", "photos", key).unwrap_err();
        assert!(refused.to_string().contains("would reach another object"));
    }
    for key in ["...", "a/..b", "a/%2e%2e/b", ".a/b."] {
        object("eu-north-1", "photos", key).unwrap();
    }
}

#[test]
fn a_bucket_with_dots_is_named_in_the_path() {
    assert_eq!(
        object("eu-north-1", "my.photos", "a b").unwrap(),
        "https://s3.eu-north-1.amazonaws.com/my.photos/a%20b"
    );
}

#[test]
fn what_a_header_cannot_carry_is_refused_before_it_is_sent() {
    let write = |name: &str, value: &str| Write {
        metadata: [(name.to_owned(), value.to_owned())].into(),
        ..Write::default()
    };
    for (name, value) in [("a b", "c"), ("a", "b\nc")] {
        assert!(writing("eu-north-1", "photos", "k", write(name, value)).is_err());
    }
}
