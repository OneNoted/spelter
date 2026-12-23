use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use aws_config::stalled_stream_protection::StalledStreamProtectionConfig;
use aws_sdk_s3::config::retry::{RetryConfig, RetryPartition};
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{AsyncSleep, SharedAsyncSleep, Sleep};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

use super::*;

#[derive(Clone, Debug)]
struct Answer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn answer_of(status: u16, headers: &[(&'static str, &str)], body: &str) -> Answer {
    let headers = headers
        .iter()
        .map(|(name, value)| (*name, (*value).to_owned()));
    Answer {
        status,
        headers: headers.collect(),
        body: body.to_owned(),
    }
}

#[derive(Clone, Debug, Default)]
struct Waits(Arc<Mutex<Vec<Duration>>>);

impl AsyncSleep for Waits {
    fn sleep(&self, duration: Duration) -> Sleep {
        self.0.lock().unwrap().push(duration);
        Sleep::new(std::future::ready(()))
    }
}

struct Scripted {
    answers: Mutex<VecDeque<Result<Answer>>>,
    sent: Mutex<Vec<(String, Vec<u8>)>>,
    waits: Waits,
}

impl Scripted {
    fn new(answers: impl IntoIterator<Item = Result<Answer>>) -> Self {
        Scripted {
            answers: Mutex::new(answers.into_iter().collect()),
            sent: Mutex::default(),
            waits: Waits::default(),
        }
    }
}

impl Line for Scripted {
    async fn fetch(&self, request: Request<Bytes>) -> Result<Response<Unread>> {
        let head = format!(
            "{} {} {:?}",
            request.method(),
            request.uri(),
            request.headers()
        );
        let body = request.into_body().to_vec();
        self.sent.lock().unwrap().push((head, body));
        let answer = self.answers.lock().unwrap().pop_front().unwrap()?;
        let mut response = Response::builder().status(answer.status);
        for (name, value) in answer.headers {
            response = response.header(name, value);
        }
        let body = stream::iter([Ok(answer.body.into())]).boxed();
        Ok(response.body(body).unwrap())
    }

    async fn pause(&self, duration: Duration) {
        self.waits.0.lock().unwrap().push(duration);
    }

    fn chance(&self) -> f64 {
        1.0
    }
}

fn request() -> Request<Bytes> {
    let request = Request::post("https://aws.example/a?b");
    request.body("body".into()).unwrap()
}

struct Amazon {
    _server: Option<MockServer>,
    waits: Waits,
    config: aws_config::SdkConfig,
}

impl Amazon {
    async fn answering(answers: Vec<Answer>) -> Self {
        let server = MockServer::start().await;
        let answers = Mutex::new(VecDeque::from(answers));
        let respond = move |_: &wiremock::Request| {
            let answer = answers.lock().unwrap().pop_front();
            let answer = answer.unwrap_or(answer_of(418, &[], ""));
            let mut response = ResponseTemplate::new(answer.status).set_body_string(answer.body);
            for (name, value) in &answer.headers {
                response = response.insert_header(*name, value.as_str());
            }
            response
        };
        Mock::given(any())
            .respond_with(respond)
            .mount(&server)
            .await;
        let uri = server.uri();
        Self::at(&uri, Some(server)).await
    }

    async fn at(uri: &str, server: Option<MockServer>) -> Self {
        let waits = Waits::default();
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region("eu-north-1")
            .endpoint_url(uri)
            .credentials_provider(aws_credential_types::Credentials::for_tests())
            .sleep_impl(SharedAsyncSleep::new(waits.clone()))
            .timeout_config(TimeoutConfig::disabled())
            .stalled_stream_protection(StalledStreamProtectionConfig::disabled())
            .identity_cache(aws_config::identity::IdentityCache::no_cache())
            .retry_config(RetryConfig::standard().with_use_static_exponential_base(true))
            .load()
            .await;
        Amazon {
            _server: server,
            waits,
            config,
        }
    }

    async fn asked(&self, service: Service, partition: &RetryPartition) -> Vec<Duration> {
        let partition = partition.clone();
        match service {
            Service::Bedrock => unreachable!("Amazon's client for it is not here"),
            Service::S3 => {
                let config = aws_sdk_s3::config::Builder::from(&self.config);
                let config = config.retry_partition(partition).force_path_style(true);
                let client = aws_sdk_s3::Client::from_conf(config.build());
                let _ = client.delete_object().bucket("b").key("k").send().await;
            }
            Service::Sqs => {
                let config = aws_sdk_sqs::config::Builder::from(&self.config);
                let client =
                    aws_sdk_sqs::Client::from_conf(config.retry_partition(partition).build());
                let sent = client.send_message().queue_url("https://q/1/q");
                let _ = sent.message_body("m").send().await;
            }
            Service::Lambda => {
                let config = aws_sdk_lambda::config::Builder::from(&self.config);
                let client =
                    aws_sdk_lambda::Client::from_conf(config.retry_partition(partition).build());
                let _ = client.invoke().function_name("f").send().await;
            }
        }
        std::mem::take(&mut *self.waits.0.lock().unwrap())
    }
}

fn partition() -> RetryPartition {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    RetryPartition::new(format!("test-{}", NEXT.fetch_add(1, Relaxed)))
}

fn refusal_of(service: Service, status: u16, code: &str) -> Answer {
    match service {
        Service::Bedrock => unreachable!("Amazon's client for it is not here"),
        Service::S3 => {
            let body = format!("<Error><Code>{code}</Code><Message>no</Message></Error>");
            answer_of(status, &[], &body)
        }
        Service::Sqs => {
            let body = format!(r#"{{"__type":"com.amazonaws.sqs#{code}","message":"no"}}"#);
            answer_of(status, &[], &body)
        }
        Service::Lambda => answer_of(
            status,
            &[("x-amzn-errortype", &format!("{code}:http://x"))],
            r#"{"Message":"no"}"#,
        ),
    }
}

fn accepted(service: Service) -> Answer {
    match service {
        Service::Bedrock => unreachable!("Amazon's client for it is not here"),
        Service::S3 => answer_of(204, &[], ""),
        Service::Sqs => answer_of(
            200,
            &[],
            r#"{"MessageId":"m","MD5OfMessageBody":"6f8f57715090da2632453988d9a1501b"}"#,
        ),
        Service::Lambda => answer_of(200, &[], "1"),
    }
}

const SERVICES: [Service; 3] = [Service::S3, Service::Sqs, Service::Lambda];

const CODES: [&str; 22] = [
    "Throttling",
    "ThrottlingException",
    "ThrottledException",
    "RequestThrottledException",
    "TooManyRequestsException",
    "ProvisionedThroughputExceededException",
    "TransactionInProgressException",
    "RequestLimitExceeded",
    "BandwidthLimitExceeded",
    "LimitExceededException",
    "RequestThrottled",
    "SlowDown",
    "PriorRequestNotComplete",
    "EC2ThrottledException",
    "RequestTimeout",
    "RequestTimeoutException",
    "InternalError",
    "InternalFailure",
    "ServiceUnavailable",
    "AccessDenied",
    "ExpiredToken",
    "NoSuchKey",
];

async fn compare(service: Service, answers: Vec<Answer>) {
    let amazon = Amazon::answering(answers.clone()).await;
    let theirs = amazon.asked(service, &partition()).await;
    let line = Scripted::new(answers.iter().cloned().map(Ok));
    let answered = attempts(&line, &Quota::new(), service, request(), true)
        .await
        .unwrap();
    assert_eq!(
        *line.waits.0.lock().unwrap(),
        theirs,
        "{service:?} {answers:?}"
    );
    let sent = std::mem::take(&mut *line.sent.lock().unwrap());
    assert_eq!(sent.len(), theirs.len() + 1);
    assert!(sent.iter().all(|again| *again == sent[0]), "{sent:?}");
    let last = &answers[theirs.len()];
    assert_eq!(answered.status().as_u16(), last.status);
    let body = match answered.into_body() {
        Ok(unread) => read(unread).await.unwrap(),
        Err(refusal) => refusal,
    };
    assert_eq!(body, last.body);
}

#[tokio::test]
async fn a_worker_tries_again_when_amazons_client_does_and_waits_as_long() {
    let mut cases = Vec::new();
    for service in SERVICES {
        for code in CODES {
            for status in [400, 503] {
                cases.push((service, vec![refusal_of(service, status, code); 3]));
            }
        }
        for status in [
            301, 400, 403, 404, 408, 409, 412, 429, 500, 501, 502, 503, 504, 505,
        ] {
            cases.push((service, vec![answer_of(status, &[], ""); 3]));
            let page = answer_of(status, &[], "<html><body>busy</body></html>");
            cases.push((service, vec![page; 3]));
        }
        for failures in [1, 2] {
            let mut answers = vec![refusal_of(service, 503, "SlowDown"); failures];
            answers.push(accepted(service));
            cases.push((service, answers));
        }
        let mixed = [
            (503, "SlowDown"),
            (500, "InternalFailure"),
            (403, "AccessDenied"),
        ];
        let mixed = mixed.map(|(status, code)| refusal_of(service, status, code));
        cases.push((service, mixed.to_vec()));
        for after in ["0", "700", "3000", "9000", "soon", "-1"] {
            for (status, code) in [
                (503, "SlowDown"),
                (400, "RequestTimeout"),
                (500, "InternalFailure"),
            ] {
                let mut asked = refusal_of(service, status, code);
                asked.headers.push(("x-amz-retry-after", after.to_owned()));
                cases.push((service, vec![asked; 3]));
            }
            let bare = answer_of(429, &[("x-amz-retry-after", after)], "");
            cases.push((service, vec![bare; 3]));
        }
    }
    while !cases.is_empty() {
        let some = cases.split_off(cases.len().saturating_sub(16));
        let compared = some
            .into_iter()
            .map(|(service, answers)| compare(service, answers));
        spelter::futures::future::join_all(compared).await;
    }
}

#[tokio::test]
async fn a_worker_tries_again_when_aws_gives_no_answer() {
    for service in SERVICES {
        let amazon = Amazon::at("http://127.0.0.1:9", None).await;
        let theirs = amazon.asked(service, &partition()).await;
        let lost = || Err(Error::not_ready("Network connection lost."));
        let line = Scripted::new([lost(), lost(), lost()]);
        let answered = attempts(&line, &Quota::new(), service, request(), true).await;
        assert_eq!(
            answered.err().unwrap().to_string(),
            "Network connection lost."
        );
        assert_eq!((theirs.len(), &*line.waits.0.lock().unwrap()), (2, &theirs));
    }
    let line = Scripted::new([Err(Error::msg("aws_host_not_allowed: x"))]);
    let refused = attempts(&line, &Quota::new(), Service::S3, request(), true).await;
    assert_eq!(
        refused.err().unwrap().to_string(),
        "aws_host_not_allowed: x"
    );
}

#[tokio::test]
async fn an_outage_uses_the_quota_up_and_answers_fill_it_as_with_amazons_client() {
    for (status, code) in [(503, "SlowDown"), (500, "InternalFailure")] {
        let refused = refusal_of(Service::S3, status, code);
        let calls = [vec![false; 60], vec![true; 20], vec![false; 4]].concat();
        let failing = Arc::new(Mutex::new(false));
        let now = failing.clone();
        let respond = move |_: &wiremock::Request| match *now.lock().unwrap() {
            true => ResponseTemplate::new(status).set_body_string(refused.body.clone()),
            false => ResponseTemplate::new(204),
        };
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(respond)
            .mount(&server)
            .await;
        let amazon = Amazon::at(&server.uri(), None).await;
        let config = aws_sdk_s3::config::Builder::from(&amazon.config);
        let config = config.retry_partition(partition()).force_path_style(true);
        let client = aws_sdk_s3::Client::from_conf(config.build());
        let quota = Quota::new();
        let (mut theirs, mut mine) = (Vec::new(), Vec::new());
        for succeeds in calls {
            *failing.lock().unwrap() = !succeeds;
            let _ = client.delete_object().bucket("b").key("k").send().await;
            theirs.push(std::mem::take(&mut *amazon.waits.0.lock().unwrap()));
            let answer = match succeeds {
                true => accepted(Service::S3),
                false => refusal_of(Service::S3, status, code),
            };
            let line = Scripted::new([Ok(answer.clone()), Ok(answer.clone()), Ok(answer)]);
            let _ = attempts(&line, &quota, Service::S3, request(), true).await;
            mine.push(std::mem::take(&mut *line.waits.0.lock().unwrap()));
        }
        assert_eq!(mine, theirs, "{code}");
        assert!(mine[59].is_empty() && mine[0].len() == 2, "{mine:?}");
    }
}
