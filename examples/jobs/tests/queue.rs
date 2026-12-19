use spelter::{Action, MemoryState, Options, Stack, serde_json::json};
use spelter_aws::lambda::testing::{LocalLambda, with_local_bootstrap};
use spelter_aws::{lambda, sqs};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Stands in for S3 on a local port: answers every request with 200 and
/// records each request line.
fn local_s3() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut received = Vec::new();
            let mut chunk = [0; 4096];
            let complete = |received: &[u8]| {
                let text = String::from_utf8_lossy(received);
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    return false;
                };
                let length = head
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse::<usize>().ok());
                match length {
                    Some(length) => body.len() >= length,
                    None => {
                        !head.to_ascii_lowercase().contains("chunked") || body.ends_with("\r\n\r\n")
                    }
                }
            };
            while !complete(&received) {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => received.extend_from_slice(&chunk[..read]),
                }
            }
            let line = String::from_utf8_lossy(&received);
            seen.lock()
                .unwrap()
                .push(line.lines().next().unwrap_or_default().to_owned());
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        }
    });
    (address, requests)
}

#[tokio::test]
async fn lambda_returns_only_failed_ids_and_accepts_a_retry() {
    let (s3, requests) = local_s3();
    let local = LocalLambda::start().await.unwrap();
    let mut handler = tokio::process::Command::new(env!("CARGO_BIN_EXE_jobs"))
        .envs(local.env("Consume", "test"))
        .envs(local.wiring(&json!({"archive": "archive", "@event": "arn:local:queue"})))
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("AWS_REGION", "us-east-1")
        .env("AWS_ACCESS_KEY_ID", "local")
        .env("AWS_SECRET_ACCESS_KEY", "local")
        .env("AWS_ENDPOINT_URL_S3", &s3)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let exchange = async {
        let job = |body: &str| json!({"body": body}).to_string();
        let batch = json!({"Records": [
            {"messageId": "one", "body": job("hello")},
            {"messageId": "two", "body": job("retry-once"), "attributes": {"ApproximateReceiveCount": "1"}},
            {"messageId": "three", "body": job("world")},
            {"messageId": "four", "body": "not-json"}
        ]});
        let response = local.invoke(&batch).await.unwrap();
        assert_eq!(
            response,
            json!({"batchItemFailures": [{"itemIdentifier": "two"}, {"itemIdentifier": "four"}]})
        );
        let retry = json!({"Records": [
            {"messageId": "two", "body": job("retry-once"), "attributes": {"ApproximateReceiveCount": "2"}}
        ]});
        assert_eq!(
            local.invoke(&retry).await.unwrap(),
            json!({"batchItemFailures": []})
        );
    };
    tokio::time::timeout(Duration::from_secs(15), exchange)
        .await
        .unwrap();
    handler.kill().await.unwrap();
    // Each job the consumer processed went to the archive under its ID.
    let archived: Vec<_> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|line| line.split(['?', ' ']).nth(1).unwrap_or_default().to_owned())
        .collect();
    assert_eq!(archived, ["/archive/one", "/archive/three", "/archive/two"]);
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_queue_binds_both_lambdas_and_owns_its_mapping() {
    with_local_bootstrap(queue_lifecycle()).await.unwrap();
}

async fn queue_lifecycle() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let lambda = aws_sdk_lambda::Client::new(&config);
    let sqs = aws_sdk_sqs::Client::new(&config);
    let app = Stack::new("jobs")
        .state(MemoryState::new())
        .program(jobs::stack);
    let options = Options::stage("test");
    let deployment = app.deploy(&options).await.unwrap();
    let arn: String = deployment.output("arn").unwrap();
    let url: String = deployment.output("url").unwrap();
    let listed = app
        .list::<spelter_aws::sqs::Queue<jobs::Job>>(&options)
        .await
        .unwrap();
    assert!(listed.iter().any(|q| q.arn == arn && q.url == url));
    let mappings = lambda
        .list_event_source_mappings()
        .event_source_arn(&arn)
        .send()
        .await
        .unwrap();
    let mapping = &mappings.event_source_mappings()[0];
    assert_eq!(
        mapping.uuid(),
        deployment.resources["ConsumeSubscription"]["uuid"].as_str()
    );
    assert_eq!(
        mapping.function_response_types()[0].as_str(),
        "ReportBatchItemFailures"
    );
    let subscriptions = app
        .list::<spelter_aws::sqs::Subscription>(&options)
        .await
        .unwrap();
    assert!(
        subscriptions
            .iter()
            .any(|m| Some(m.uuid.as_str()) == mapping.uuid() && m.partial_failures)
    );
    let functions = app
        .list_kind("AWS.Lambda.Function", &options)
        .await
        .unwrap();
    let name = deployment.output::<String>("consume").unwrap();
    let handler = functions.iter().find(|f| f["name"] == name).unwrap();
    assert_eq!(
        handler["code_sha256"],
        deployment.resources["Consume"]["code_sha256"]
    );
    let drift = app.drift(&options).await.unwrap();
    assert_eq!(drift.exit_code(), 0, "{drift:?}");
    let edit = || lambda.update_function_configuration().function_name(&name);
    let environment = aws_sdk_lambda::types::Environment::builder()
        .variables("EXTERNAL", "transient")
        .build();
    let independent_changes = [
        edit().memory_size(512),
        edit().timeout(17),
        edit().environment(environment),
    ];
    let alias = deployment.resources["Consume"]["arn"]
        .as_str()
        .unwrap()
        .to_owned();
    for change in independent_changes {
        // Callers reach the function's alias, so an edit reaches them
        // when it is published and the alias moved, as the console's
        // deploy does.
        change.send().await.unwrap();
        let version = publish(&lambda, &name).await;
        lambda
            .update_alias()
            .function_name(&name)
            .name("live")
            .function_version(version)
            .send()
            .await
            .unwrap();
        let drift = app.drift(&options).await.unwrap();
        assert_eq!(drift.resources["Consume"], spelter::Drift::Changed);
        app.repair(&options).await.unwrap();
        assert_eq!(app.drift(&options).await.unwrap().exit_code(), 0);
    }
    // Pointing the alias back at an older version is drift too.
    let versions = lambda
        .list_versions_by_function()
        .function_name(&name)
        .send()
        .await
        .unwrap();
    let older = versions
        .versions()
        .iter()
        .filter_map(|v| v.version()?.parse::<u32>().ok())
        .min()
        .unwrap();
    lambda
        .update_alias()
        .function_name(&name)
        .name("live")
        .function_version(older.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(
        app.drift(&options).await.unwrap().resources["Consume"],
        spelter::Drift::Changed
    );
    app.repair(&options).await.unwrap();
    assert_eq!(app.drift(&options).await.unwrap().exit_code(), 0);
    let live = lambda
        .get_function_configuration()
        .function_name(&alias)
        .send()
        .await
        .unwrap();
    assert_eq!(live.memory_size(), Some(256));
    assert_eq!(live.timeout(), Some(10));
    assert!(
        !live
            .environment()
            .unwrap()
            .variables()
            .unwrap()
            .contains_key("EXTERNAL")
    );
    lambda
        .update_event_source_mapping()
        .uuid(mapping.uuid().unwrap())
        .batch_size(2)
        .send()
        .await
        .unwrap();
    sqs.set_queue_attributes()
        .queue_url(&url)
        .attributes(
            aws_sdk_sqs::types::QueueAttributeName::VisibilityTimeout,
            "210",
        )
        .send()
        .await
        .unwrap();
    let drift = app.drift(&options).await.unwrap();
    assert_eq!(drift.resources["Jobs"], spelter::Drift::Changed);
    assert_eq!(
        drift.resources["ConsumeSubscription"],
        spelter::Drift::Changed
    );
    app.repair(&options).await.unwrap();
    assert_eq!(app.drift(&options).await.unwrap().exit_code(), 0);
    // A mapping that stops polling is drift, and repair turns it on again.
    set_polling(&lambda, mapping.uuid().unwrap(), false).await;
    let drift = app.drift(&options).await.unwrap();
    assert_eq!(
        drift.resources["ConsumeSubscription"],
        spelter::Drift::Changed
    );
    app.repair(&options).await.unwrap();
    settles(&lambda, mapping.uuid().unwrap(), "Enabled").await;
    assert_eq!(app.drift(&options).await.unwrap().exit_code(), 0);
    let role: String = deployment.output("role").unwrap();
    let policy = aws_sdk_iam::Client::new(&config)
        .get_role_policy()
        .role_name(role)
        .policy_name("spelter-bindings")
        .send()
        .await
        .unwrap();
    assert!(policy.policy_document().contains("ReceiveMessage"));
    assert!(!policy.policy_document().contains("SendMessage"));
    assert!(app.plan(&options).await.unwrap().is_noop());
    let local = LocalLambda::start().await.unwrap();
    let mut publisher = tokio::process::Command::new(env!("CARGO_BIN_EXE_jobs"))
        .envs(local.env("Publish", "test"))
        .envs(local.wiring(&json!({"jobs":url})))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let sent = tokio::time::timeout(
        Duration::from_secs(15),
        local.invoke(&json!({"body":"first"})),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(sent.is_string());
    publisher.kill().await.unwrap();
    app.destroy(&options).await.unwrap();
    assert!(
        lambda
            .list_event_source_mappings()
            .event_source_arn(&arn)
            .send()
            .await
            .unwrap()
            .event_source_mappings()
            .is_empty()
    );
    assert!(
        sqs.get_queue_attributes()
            .queue_url(url)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn http_calls_the_publisher_and_the_queue_retries_only_the_failed_job() {
    use aws_sdk_sqs::types::QueueAttributeName as Attr;
    use spelter_aws::lambda::testing::LocalStack;

    let config = spelter_aws::emulator::config().await.unwrap();
    let sqs = aws_sdk_sqs::Client::new(&config);
    let app = Stack::new("jobs").program(jobs::stack);
    let binary = std::env::var_os("SPELTER_TEST_BOOTSTRAP")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_jobs").into());
    let mut local = LocalStack::start(&app, "test_dev", binary).await.unwrap();
    let url = local.deployment.output::<String>("url").unwrap();
    let mut logs = local.logs();
    let submit = local.function("Submit").unwrap();
    assert_eq!(submit.http("GET", "/", "").await.unwrap().status, 405);
    sqs.set_queue_attributes()
        .queue_url(&url)
        .attributes(Attr::VisibilityTimeout, "3")
        .send()
        .await
        .unwrap();

    let mut ids = Vec::new();
    for job in ["first", "retry-once"] {
        let response = submit.http("POST", "/", job).await.unwrap();
        assert_eq!(response.status, 202, "{}", response.text());
        assert!(!response.body.is_empty());
        ids.push(response.text());
    }
    assert_ne!(ids[0], ids[1]);
    let aws = spelter_aws::Aws::from_config(config);
    let sender = aws
        .client::<spelter_aws::sqs::Send<jobs::Jobs>>(&local.deployment, "Jobs")
        .await
        .unwrap();
    let direct = sender
        .send(&jobs::Job {
            body: "from deploy".into(),
        })
        .await
        .unwrap();
    assert!(!ids.contains(&direct));
    let counts = async || {
        let attrs = sqs
            .get_queue_attributes()
            .queue_url(&url)
            .attribute_names(Attr::ApproximateNumberOfMessages)
            .attribute_names(Attr::ApproximateNumberOfMessagesNotVisible)
            .send()
            .await
            .unwrap()
            .attributes
            .unwrap();
        (
            attrs[&Attr::ApproximateNumberOfMessages]
                .parse::<u32>()
                .unwrap(),
            attrs[&Attr::ApproximateNumberOfMessagesNotVisible]
                .parse::<u32>()
                .unwrap(),
        )
    };
    let verify = async {
        let mut seen = Vec::new();
        while seen.len() < 4 {
            let line = logs.recv().await.unwrap();
            if line.function == "Consume"
                && line.stream == spelter_aws::lambda::testing::Stream::Stdout
            {
                seen.push(line.message);
            }
        }
        seen.sort();
        let mut expected = [
            format!("processed {} attempt 1", ids[0]),
            format!("retry {}", ids[1]),
            format!("processed {} attempt 2", ids[1]),
            format!("processed {direct} attempt 1"),
        ];
        expected.sort();
        assert_eq!(seen, expected);
        while counts().await != (0, 0) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        () = verify => (),
        stopped = local.wait() => panic!("a dev service exited: {stopped:?}"),
        () = tokio::time::sleep(Duration::from_secs(12)) => panic!("undelivered jobs: {:?}", counts().await),
    }
}

/// What a consumer was given before its event chose its trigger: the
/// right to poll the queue, as a binding of its own.
struct PollJobs;

impl spelter::Bindings<lambda::Function> for PollJobs {
    type Wiring = String;

    fn grant(cx: &spelter::Scope) -> spelter::Result<spelter::Grant<lambda::Function, String>> {
        let queue = cx.resolve::<jobs::Jobs>();
        Ok(spelter::Grant::new("AWS.SQS.QueueEventSource", &queue.arn)
            .may("consume", &queue)
            .allow(spelter_aws::iam::Statement::allow(
                [
                    "sqs:ReceiveMessage",
                    "sqs:DeleteMessage",
                    "sqs:GetQueueAttributes",
                ],
                [&queue.arn],
            )))
    }

    async fn connect(_: String, _: &lambda::Env) -> spelter::Result<Self> {
        Ok(PollJobs)
    }
}

async fn poll(_: &PollJobs, _: String) -> spelter::Result<String> {
    Ok(String::new())
}

async fn drain(_: &(), batch: sqs::Batch<jobs::Jobs>) -> spelter::Result<()> {
    batch.process(|_| async { Ok(()) }).await
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_consumer_keeps_the_mapping_its_program_named() {
    with_local_bootstrap(upgrade()).await.unwrap();
}

/// A consumer deployed when the program named its mapping `Delivery`
/// upgrades to one whose event declares the mapping: the plan renames the
/// mapping, replaces nothing, and leaves nothing to do.
async fn upgrade() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let client = aws_sdk_lambda::Client::new(&config);
    let state = MemoryState::new();
    let options = Options::stage("upgrade");
    let before = Stack::new("jobs")
        .state(state.clone())
        .program(|cx| async move {
            let queue = cx.add(jobs::Jobs);
            let consumer = cx.add(lambda::Function::new("Consume").handler(poll));
            cx.add(sqs::Subscription::new(
                "Delivery",
                &queue.arn,
                &consumer.arn,
            ));
            Ok(spelter::outputs! { arn: queue.arn })
        });
    let deployment = before.deploy(&options).await.unwrap();
    let uuid = deployment.resources["Delivery"]["uuid"].clone();
    let after = Stack::new("jobs")
        .state(state.clone())
        .program(|cx| async move {
            let queue = cx.add(jobs::Jobs);
            cx.add(
                lambda::Function::new("Consume")
                    .handler(drain)
                    .subscription_renamed_from("Delivery"),
            );
            Ok(spelter::outputs! { arn: queue.arn })
        });
    let plan = after.plan(&options).await.unwrap();
    let mapping = plan.change("ConsumeSubscription").unwrap();
    assert_eq!(mapping.renamed_from.as_deref(), Some("Delivery"), "{plan}");
    assert!(plan.change("Delivery").is_none(), "{plan}");
    for change in &plan.changes {
        assert!(
            !matches!(
                change.action,
                Action::Create | Action::Adopt | Action::Replace | Action::Delete
            ),
            "{plan}"
        );
    }
    let deployment = after.deploy(&options).await.unwrap();
    assert_eq!(deployment.resources["ConsumeSubscription"]["uuid"], uuid);
    assert!(after.plan(&options).await.unwrap().is_noop());
    let arn: String = deployment.output("arn").unwrap();
    let mappings = client
        .list_event_source_mappings()
        .event_source_arn(&arn)
        .send()
        .await
        .unwrap();
    assert_eq!(mappings.event_source_mappings().len(), 1);
    after.destroy(&options).await.unwrap();
}

/// Publish `$LATEST` once Lambda has taken the last change to it.
async fn publish(lambda: &aws_sdk_lambda::Client, name: &str) -> String {
    loop {
        match lambda.publish_version().function_name(name).send().await {
            Ok(published) => return published.version().unwrap().to_owned(),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|e| e.is_resource_conflict_exception()) =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => panic!("{error:?}"),
        }
    }
}

/// Turn a mapping's polling on or off, as `dev` does for its own stage,
/// and wait until Lambda has.
async fn set_polling(lambda: &aws_sdk_lambda::Client, uuid: &str, enabled: bool) {
    lambda
        .update_event_source_mapping()
        .uuid(uuid)
        .enabled(enabled)
        .send()
        .await
        .unwrap();
    settles(lambda, uuid, if enabled { "Enabled" } else { "Disabled" }).await;
}

/// Wait up to half a minute for a mapping to reach `wanted`.
async fn settles(lambda: &aws_sdk_lambda::Client, uuid: &str, wanted: &str) {
    let state = async || {
        lambda
            .get_event_source_mapping()
            .uuid(uuid)
            .send()
            .await
            .unwrap()
            .state()
            .unwrap_or_default()
            .to_owned()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let now = state().await;
        if now == wanted {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the mapping stayed {now}, not {wanted}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

spelter::declare! {
    /// Hides a message for half a minute.
    Brief: sqs::Queue<jobs::Job> = sqs::Queue::new("Brief").visibility_timeout(30u32);
}

async fn brief(_: &(), batch: sqs::Batch<Brief>) -> spelter::Result<()> {
    batch.process(|_| async { Ok(()) }).await
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_consumer_cannot_outlast_its_queue_and_batches_as_it_says() {
    with_local_bootstrap(batches()).await.unwrap();
}

/// Planning refuses a consumer whose timeout exceeds its queue's
/// visibility timeout, when it is first deployed and when its timeout is
/// raised later, which Lambda itself does not check. What the consumer
/// says about batches reaches the mapping and stays put.
async fn batches() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let client = aws_sdk_lambda::Client::new(&config);
    let state = MemoryState::new();
    let options = Options::stage("batches");
    let consumer = |timeout: u32, size: u32| {
        Stack::new("jobs")
            .state(state.clone())
            .program(move |cx| async move {
                let queue = cx.add(Brief);
                cx.add(
                    lambda::Function::new("Skim")
                        .handler(brief)
                        .timeout(timeout)
                        .batch_size(size)
                        .batch_window(2u32)
                        .max_concurrency(3u32),
                );
                Ok(spelter::outputs! { arn: queue.arn })
            })
    };
    let refused = |error: spelter::Error| {
        let error = error.to_string();
        assert!(
            error.contains("the consumer may run for 60 seconds, longer than its queue hides a message it hands out (30 seconds)"),
            "{error}"
        );
    };
    refused(consumer(60, 20).plan(&options).await.unwrap_err());

    let deployment = consumer(20, 20).deploy(&options).await.unwrap();
    let arn: String = deployment.output("arn").unwrap();
    let mappings = client
        .list_event_source_mappings()
        .event_source_arn(&arn)
        .send()
        .await
        .unwrap();
    let mapping = &mappings.event_source_mappings()[0];
    assert_eq!(mapping.batch_size(), Some(20));
    assert_eq!(mapping.maximum_batching_window_in_seconds(), Some(2));
    assert_eq!(
        mapping
            .scaling_config()
            .and_then(|c| c.maximum_concurrency()),
        Some(3)
    );
    assert_eq!(
        mapping.function_response_types()[0].as_str(),
        "ReportBatchItemFailures"
    );
    assert!(consumer(20, 20).plan(&options).await.unwrap().is_noop());
    assert_eq!(
        consumer(20, 20).drift(&options).await.unwrap().exit_code(),
        0
    );

    // Raising the timeout later is refused too.
    refused(consumer(60, 20).plan(&options).await.unwrap_err());

    // A new batch size updates the mapping in place, and an update turns
    // on a mapping that an earlier local deploy left off.
    let uuid = mapping.uuid().unwrap();
    set_polling(&client, uuid, false).await;
    let plan = consumer(20, 40).plan(&options).await.unwrap();
    assert_eq!(
        plan.change("SkimSubscription").unwrap().action,
        Action::Update,
        "{plan}"
    );
    consumer(20, 40).deploy(&options).await.unwrap();
    settles(&client, uuid, "Enabled").await;
    consumer(20, 40).destroy(&options).await.unwrap();
}

// The SDK contract is shared with external providers. Use SQS operations
// directly to inspect the actual objects in the test's private emulator.
mod conformance {
    use aws_sdk_sqs::{Client, types::QueueAttributeName::VisibilityTimeout};
    use spelter::Result;
    use spelter::testing::{ProviderFixture, Revision, check_approvals, check_provider};
    use spelter_aws::Aws;

    /// The provider suite's queue carries plain text.
    type Queue = spelter_aws::sqs::Queue<String>;

    #[derive(Clone)]
    struct Queues {
        sdk: aws_config::SdkConfig,
        client: Client,
    }

    fn expected(revision: Revision) -> (&'static str, u32) {
        match revision {
            Revision::Initial => ("fixture-inbox", 15),
            Revision::Updated => ("fixture-inbox", 45),
            Revision::Replaced => ("fixture-outbox", 60),
        }
    }

    impl Queues {
        async fn url(&self, revision: Revision) -> Result<String> {
            let response = self
                .client
                .get_queue_url()
                .queue_name(expected(revision).0)
                .send()
                .await?;
            Ok(response.queue_url.expect("SQS queue URL"))
        }

        async fn check_timeout(&self, url: &str, seconds: u32) -> Result<()> {
            let attrs = self
                .client
                .get_queue_attributes()
                .queue_url(url)
                .attribute_names(VisibilityTimeout)
                .send()
                .await?;
            assert_eq!(
                attrs.attributes().unwrap()[&VisibilityTimeout],
                seconds.to_string()
            );
            Ok(())
        }
    }

    impl ProviderFixture for Queues {
        type Resource = Queue;

        fn provider(&self) -> Aws {
            Aws::from_config(self.sdk.clone())
        }

        fn resource(&self, revision: Revision) -> Queue {
            let (name, timeout) = expected(revision);
            Queue::new("Events").name(name).visibility_timeout(timeout)
        }

        fn consumer(&self, cx: &spelter::Scope, events: &spelter::Handle<Queue>) -> Result<()> {
            cx.add(Queue::new("Archive").name(spelter::interpolate!("{}-archive", events.name)));
            Ok(())
        }

        async fn check(&self, revision: Option<Revision>) -> Result<()> {
            let list = self
                .client
                .list_queues()
                .queue_name_prefix("fixture-")
                .send()
                .await?;
            assert_eq!(list.queue_urls().len(), usize::from(revision.is_some()));
            if let Some(revision) = revision {
                let url = self.url(revision).await?;
                assert_eq!(list.queue_urls(), std::slice::from_ref(&url));
                self.check_timeout(&url, expected(revision).1).await?;
            }
            Ok(())
        }

        async fn drift(&self) -> Result<()> {
            self.client
                .set_queue_attributes()
                .queue_url(self.url(Revision::Replaced).await?)
                .attributes(VisibilityTimeout, "17")
                .send()
                .await?;
            Ok(())
        }

        async fn remove(&self, revision: Revision) -> Result<()> {
            self.client
                .delete_queue()
                .queue_url(self.url(revision).await?)
                .send()
                .await?;
            Ok(())
        }

        async fn create_foreign(&self) -> Result<()> {
            self.client
                .create_queue()
                .queue_name(expected(Revision::Initial).0)
                .attributes(VisibilityTimeout, "20")
                .send()
                .await?;
            Ok(())
        }

        async fn check_foreign_and_remove(&self) -> Result<()> {
            let url = self.url(Revision::Initial).await?;
            self.check_timeout(&url, 20).await?;
            let tags = self.client.list_queue_tags().queue_url(&url).send().await?;
            assert!(tags.tags().is_none_or(|tags| tags.is_empty()));
            self.remove(Revision::Initial).await
        }
    }

    #[tokio::test]
    #[ignore = "scripts/aws-local --test"]
    async fn queues_pass_the_public_provider_suite() -> Result<()> {
        let sdk = spelter_aws::emulator::config().await?;
        let fixture = Queues {
            client: Client::new(&sdk),
            sdk,
        };
        check_provider(fixture.clone()).await?;
        check_approvals(fixture).await
    }
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_recorded_mapping_that_is_gone_is_found_by_its_tags_made_again_or_refused() {
    with_local_bootstrap(gone()).await.unwrap();
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_destroy_deletes_its_own_mapping_and_leaves_another_of_the_same_queue() {
    with_local_bootstrap(left_behind()).await.unwrap();
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_mapping_pointed_back_at_latest_is_named_and_moved_before_latest_changes() {
    with_local_bootstrap(pointed_back()).await.unwrap();
}

fn consumer(state: &MemoryState, memory: u32) -> spelter::App {
    consumer_that(state, memory, false)
}

fn consumer_that(state: &MemoryState, memory: u32, finishes: bool) -> spelter::App {
    Stack::new("jobs")
        .state(state.clone())
        .program(move |cx| async move {
            let queue = cx.add(jobs::Jobs);
            let function = lambda::Function::new("Consume")
                .handler(drain)
                .memory(memory);
            cx.add(if finishes {
                function.let_old_invocations_finish()
            } else {
                function
            });
            Ok(spelter::outputs! { arn: queue.arn })
        })
}

async fn left_behind() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let client = aws_sdk_lambda::Client::new(&config);
    for (stage, recorded_gone, alike) in [
        ("behind", false, false),
        ("wrongid", false, true),
        ("otherqueue", false, true),
        ("behindgone", true, false),
        ("behindalike", false, true),
    ] {
        let state = MemoryState::new();
        let options = Options::stage(stage);
        let deployment = consumer(&state, 128).deploy(&options).await.unwrap();
        let extra = Stack::new("other")
            .state(MemoryState::new())
            .program(|cx| async move {
                let other = cx.add(Brief);
                Ok(spelter::outputs! { arn: other.arn })
            });
        let queue: String = if stage == "otherqueue" {
            extra.deploy(&options).await.unwrap().output("arn").unwrap()
        } else {
            deployment.output("arn").unwrap()
        };
        let ours = deployment.resources["ConsumeSubscription"]["uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        let alias = deployment.resources["Consume"]["arn"].as_str().unwrap();
        let recorded = read_mapping(&client, &ours).await;
        let mut tags = client
            .list_tags()
            .resource(recorded.event_source_mapping_arn().unwrap())
            .send()
            .await
            .unwrap()
            .tags()
            .cloned()
            .unwrap();
        if stage == "wrongid" {
            tags.insert("spelter:id".into(), "SomeOtherSubscription".into());
        }
        let role = deployment.resources["Consume"]["name"].as_str().unwrap();
        let iam = aws_sdk_iam::Client::new(&config);
        if stage == "otherqueue" {
            let policy = json!({
                "Version": "2012-10-17",
                "Statement": [{
                    "Effect": "Allow",
                    "Action": ["sqs:ReceiveMessage", "sqs:DeleteMessage", "sqs:GetQueueAttributes"],
                    "Resource": queue
                }]
            });
            iam.put_role_policy()
                .role_name(role)
                .policy_name("extra")
                .policy_document(policy.to_string())
                .send()
                .await
                .unwrap();
        }
        let other = client
            .create_event_source_mapping()
            .event_source_arn(&queue)
            .function_name(alias.strip_suffix(":live").unwrap())
            .set_tags(alike.then_some(tags))
            .send()
            .await
            .unwrap()
            .uuid()
            .unwrap()
            .to_owned();
        if matches!(stage, "wrongid" | "otherqueue") {
            let plan = consumer(&state, 192)
                .plan(&options)
                .await
                .unwrap()
                .to_string();
            let (words, expected) = if stage == "otherqueue" {
                ("stays on $LATEST", alias.strip_suffix(":live"))
            } else {
                ("so this deploy points it at", Some(alias))
            };
            assert!(
                plan.lines()
                    .any(|line| line.contains(&other) && line.contains(words)),
                "{plan}"
            );
            consumer(&state, 192).deploy(&options).await.unwrap();
            let found = read_mapping(&client, &other).await;
            assert_eq!(found.function_arn(), expected);
        }
        if stage == "otherqueue" {
            iam.delete_role_policy()
                .role_name(role)
                .policy_name("extra")
                .send()
                .await
                .unwrap();
        }
        if recorded_gone {
            delete_mapping(&client, &ours).await;
        }
        consumer(&state, 128).destroy(&options).await.unwrap();
        assert!(
            client
                .get_event_source_mapping()
                .uuid(&ours)
                .send()
                .await
                .is_err(),
            "{stage}: the stack's own mapping stayed"
        );
        assert!(
            client
                .get_event_source_mapping()
                .uuid(&other)
                .send()
                .await
                .is_ok(),
            "{stage}: the destroy deleted a mapping that was not the stack's"
        );
        delete_mapping(&client, &other).await;
        if stage == "otherqueue" {
            extra.destroy(&options).await.unwrap();
        }
    }
}

async fn pointed_back() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let client = aws_sdk_lambda::Client::new(&config);
    let state = MemoryState::new();
    let options = Options::stage("back");
    let deployment = consumer(&state, 128).deploy(&options).await.unwrap();
    let uuid = deployment.resources["ConsumeSubscription"]["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let alias = deployment.resources["Consume"]["arn"]
        .as_str()
        .unwrap()
        .to_owned();
    let target = async || {
        read_mapping(&client, &uuid)
            .await
            .function_arn()
            .unwrap()
            .to_owned()
    };
    assert_eq!(target().await, alias);
    point_back(&client, &uuid, &alias).await;
    assert_ne!(target().await, alias);

    let named = |plan: String| {
        assert!(
            plan.contains(&format!(
                "the event source mapping {uuid} from arn:aws:sqs:"
            )) && plan.contains(&format!(
                "carries this stage's tags, so this deploy points it at {alias}"
            )),
            "{plan}"
        );
    };
    named(
        consumer(&state, 192)
            .plan(&options)
            .await
            .unwrap()
            .to_string(),
    );
    consumer(&state, 192).deploy(&options).await.unwrap();
    assert_eq!(target().await, alias);

    point_back(&client, &uuid, &alias).await;
    assert_ne!(target().await, alias);
    named(
        consumer_that(&state, 192, true)
            .plan(&options)
            .await
            .unwrap()
            .to_string(),
    );
    consumer_that(&state, 192, true)
        .deploy(&options)
        .await
        .unwrap();
    assert_eq!(target().await, alias);
    point_back(&client, &uuid, &alias).await;
    let renamed = Stack::new("jobs")
        .state(state.clone())
        .program(|cx| async move {
            use spelter::ResourceExt;
            cx.add(jobs::Jobs);
            cx.scope("inbox").add(
                lambda::Function::new("Read")
                    .handler(drain)
                    .memory(256u32)
                    .renamed_from("/Consume"),
            );
            Ok(())
        });
    named(renamed.plan(&options).await.unwrap().to_string());
    renamed.deploy(&options).await.unwrap();
    assert_eq!(target().await, alias);
    renamed.destroy(&options).await.unwrap();
}

async fn read_mapping(
    client: &aws_sdk_lambda::Client,
    uuid: &str,
) -> aws_sdk_lambda::operation::get_event_source_mapping::GetEventSourceMappingOutput {
    client
        .get_event_source_mapping()
        .uuid(uuid)
        .send()
        .await
        .unwrap_or_else(|error| panic!("mapping {uuid}: {error}"))
}

/// Delete a mapping and wait until Lambda has.
async fn delete_mapping(lambda: &aws_sdk_lambda::Client, uuid: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    // One still being created or enabled cannot be deleted yet.
    while let Err(error) = lambda.delete_event_source_mapping().uuid(uuid).send().await {
        assert!(
            error
                .as_service_error()
                .is_some_and(|e| e.is_resource_in_use_exception())
                && tokio::time::Instant::now() < deadline,
            "{error:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while lambda
        .get_event_source_mapping()
        .uuid(uuid)
        .send()
        .await
        .is_ok()
    {
        assert!(tokio::time::Instant::now() < deadline, "{uuid} stayed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The mapping state recorded is deleted behind the stack's back. The next
/// deploy that updates the subscription takes the queue's mapping to the
/// consumer that carries this subscription's tags, makes one when there is
/// none, and meets one that carries none as a first deploy would: refused,
/// and taken over when the deploy allows adoption.
async fn gone() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let client = aws_sdk_lambda::Client::new(&config);
    let state = MemoryState::new();
    let options = Options::stage("gone");
    let app = |batch: u32| {
        Stack::new("jobs")
            .state(state.clone())
            .program(move |cx| async move {
                let queue = cx.add(jobs::Jobs);
                cx.add(
                    lambda::Function::new("Consume")
                        .handler(drain)
                        .batch_size(batch),
                );
                Ok(spelter::outputs! { arn: queue.arn })
            })
    };
    let deployment = app(5).deploy(&options).await.unwrap();
    let queue: String = deployment.output("arn").unwrap();
    let recorded = |deployment: &spelter::Deployment| {
        deployment.resources["ConsumeSubscription"]["uuid"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first = recorded(&deployment);
    let alias = deployment.resources["Consume"]["arn"]
        .as_str()
        .unwrap()
        .to_owned();
    let mapping = read_mapping(&client, &first).await;
    let tags = client
        .list_tags()
        .resource(mapping.event_source_mapping_arn().unwrap())
        .send()
        .await
        .unwrap()
        .tags()
        .cloned()
        .unwrap();
    let by_hand = async |tags: &std::collections::HashMap<String, String>| {
        client
            .create_event_source_mapping()
            .event_source_arn(&queue)
            .function_name(&alias)
            .set_tags(Some(tags.clone()))
            .send()
            .await
            .unwrap()
            .uuid()
            .unwrap()
            .to_owned()
    };
    let on_queue = async || {
        client
            .list_event_source_mappings()
            .event_source_arn(&queue)
            .send()
            .await
            .unwrap()
            .event_source_mappings()
            .iter()
            .map(|m| m.uuid().unwrap().to_owned())
            .collect::<Vec<_>>()
    };

    // One with the subscription's tags takes the place of the one recorded.
    delete_mapping(&client, &first).await;
    let tagged = by_hand(&tags).await;
    let deployment = app(6).deploy(&options).await.unwrap();
    assert_eq!(recorded(&deployment), tagged);
    assert_eq!(on_queue().await, std::slice::from_ref(&tagged));
    assert!(app(6).plan(&options).await.unwrap().is_noop());

    // With none, it is made again.
    delete_mapping(&client, &tagged).await;
    let deployment = app(7).deploy(&options).await.unwrap();
    let made = recorded(&deployment);
    assert_ne!(made, tagged);
    assert_eq!(on_queue().await, std::slice::from_ref(&made));
    let batch = read_mapping(&client, &made).await.batch_size();
    assert_eq!(batch, Some(7));
    assert!(app(7).plan(&options).await.unwrap().is_noop());

    // One without this instance's tag is not this subscription's, even
    // with the stack's, stage's and ID's, as an earlier version wrote
    // them: refused while planning, and left alone.
    delete_mapping(&client, &made).await;
    let mut labels = tags.clone();
    labels.remove("spelter:instance");
    let foreign = by_hand(&labels).await;
    for attempt in [
        app(8).plan(&options).await.map(|_| ()),
        app(8).deploy(&options).await.map(|_| ()),
    ] {
        let error = attempt.unwrap_err().to_string();
        assert!(
            error.contains(
                "ConsumeSubscription: its recorded object is gone and another is in its place: it already exists and has no ownership record in this state"
            ) && error.contains("adopt"),
            "{error}"
        );
    }
    let left = read_mapping(&client, &foreign).await;
    assert_eq!(left.batch_size(), Some(10));
    let adopting = Options {
        adopt: true,
        ..options.clone()
    };
    let deployment = app(8).deploy(&adopting).await.unwrap();
    assert_eq!(recorded(&deployment), foreign);
    assert_eq!(on_queue().await, std::slice::from_ref(&foreign));
    assert!(app(8).plan(&options).await.unwrap().is_noop());
    app(8).destroy(&options).await.unwrap();
    assert!(on_queue().await.is_empty());
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn planning_counts_wiring_in_the_environment_limit() {
    with_local_bootstrap(async {
        let options = Options::stage("size");
        let state = MemoryState::new();
        let app = |bytes: usize| {
            Stack::new("jobs")
                .state(state.clone())
                .program(move |cx| async move {
                    cx.add(jobs::Jobs);
                    cx.add(
                        lambda::Function::new("Consume")
                            .handler(drain)
                            .env([("PADDING", format!("é\"{}", "x".repeat(bytes)))]),
                    );
                    Ok(())
                })
        };
        let deployed = app(0).deploy(&options).await.unwrap();
        let config = spelter_aws::emulator::config().await.unwrap();
        let client = aws_sdk_lambda::Client::new(&config);
        let name = deployed.resources["Consume"]["name"].as_str().unwrap();
        let live = client
            .get_function_configuration()
            .function_name(name)
            .send()
            .await
            .unwrap();
        let mut variables = live.environment().unwrap().variables().unwrap().clone();
        let padding = 4096 - spelter::serde_json::to_vec(&variables).unwrap().len();
        app(padding).plan(&options).await.unwrap();
        let error = app(padding + 1)
            .plan(&options)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("4097") && error.contains("4096") && !error.contains("é"),
            "{error}"
        );
        app(padding).deploy(&options).await.unwrap();
        variables
            .get_mut("PADDING")
            .unwrap()
            .push_str(&"x".repeat(padding + 1));
        let too_large = aws_sdk_lambda::types::Environment::builder()
            .set_variables(Some(variables))
            .build();
        let error = client
            .update_function_configuration()
            .function_name(name)
            .environment(too_large)
            .send()
            .await
            .unwrap_err()
            .into_service_error()
            .to_string();
        assert!(error.contains("4097"), "{error}");
        app(padding).destroy(&options).await.unwrap();
    })
    .await
    .unwrap();
}

async fn point_back(client: &aws_sdk_lambda::Client, uuid: &str, alias: &str) {
    settles(client, uuid, "Enabled").await;
    client
        .update_event_source_mapping()
        .uuid(uuid)
        .function_name(alias.strip_suffix(":live").unwrap())
        .send()
        .await
        .unwrap();
    settles(client, uuid, "Enabled").await;
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_subscription_names_the_move_when_only_batch_size_changes() {
    with_local_bootstrap(async {
        let config = spelter_aws::emulator::config().await.unwrap();
        let client = aws_sdk_lambda::Client::new(&config);
        let state = MemoryState::new();
        let options = Options::stage("batchmove");
        let app = |size: u32| {
            Stack::new("jobs")
                .state(state.clone())
                .program(move |cx| async move {
                    cx.add(
                        lambda::Function::new("Consume")
                            .handler(drain)
                            .batch_size(size),
                    );
                    Ok(())
                })
        };
        let deployed = app(5).deploy(&options).await.unwrap();
        let uuid = deployed.resources["ConsumeSubscription"]["uuid"]
            .as_str()
            .unwrap();
        let alias = deployed.resources["Consume"]["arn"].as_str().unwrap();
        point_back(&client, uuid, alias).await;
        let bare = alias.strip_suffix(":live").unwrap();
        let plan = app(6).plan(&options).await.unwrap().to_string();
        assert!(
            plan.contains(&format!(
                "the event source mapping {uuid} starts {bare}, so this deploy points it at {alias}"
            )),
            "{plan}"
        );
        app(6).deploy(&options).await.unwrap();
        let mapping = read_mapping(&client, uuid).await;
        assert_eq!(mapping.function_arn(), Some(alias));
        assert_eq!(mapping.batch_size(), Some(6));
        app(6).destroy(&options).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_recreated_alias_receives_the_mapping() {
    with_local_bootstrap(async {
        let config = spelter_aws::emulator::config().await.unwrap();
        let client = aws_sdk_lambda::Client::new(&config);
        let state = MemoryState::new();
        let options = Options::stage("lostalias");
        let deployment = consumer(&state, 128).deploy(&options).await.unwrap();
        let uuid = deployment.resources["ConsumeSubscription"]["uuid"]
            .as_str()
            .unwrap();
        let alias = deployment.resources["Consume"]["arn"].as_str().unwrap();
        point_back(&client, uuid, alias).await;
        client
            .delete_alias()
            .function_name(deployment.resources["Consume"]["name"].as_str().unwrap())
            .name("live")
            .send()
            .await
            .unwrap();
        let updated = consumer(&state, 192);
        updated.deploy(&options).await.unwrap();
        assert_eq!(
            read_mapping(&client, uuid).await.function_arn(),
            Some(alias)
        );
        updated.destroy(&options).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_subscription_added_between_renames_keeps_its_mapping() {
    with_local_bootstrap(async {
        use spelter::ResourceExt;
        let config = spelter_aws::emulator::config().await.unwrap();
        let client = aws_sdk_lambda::Client::new(&config);
        let state = MemoryState::new();
        let options = Options::stage("latequeue");
        let app = |step: u8| {
            Stack::new("jobs")
                .state(state.clone())
                .program(move |cx| async move {
                    match step {
                        1 => {
                            cx.add(lambda::Function::new("First").handler(echo_job));
                        }
                        2 => {
                            cx.add(
                                lambda::Function::new("Second")
                                    .handler(drain)
                                    .renamed_from("First"),
                            );
                        }
                        _ => {
                            cx.add(
                                lambda::Function::new("Third")
                                    .handler(drain)
                                    .memory(192u32)
                                    .renamed_from("Second"),
                            );
                        }
                    }
                    Ok(())
                })
        };
        app(1).deploy(&options).await.unwrap();
        let deployed = app(2).deploy(&options).await.unwrap();
        let uuid = deployed.resources["SecondSubscription"]["uuid"]
            .as_str()
            .unwrap();
        let alias = deployed.resources["Second"]["arn"].as_str().unwrap();
        point_back(&client, uuid, alias).await;
        let plan = app(3).plan(&options).await.unwrap().to_string();
        assert!(
            plan.lines().any(|line| line.contains(uuid)
                && line.contains(
                    "reads a queue this function consumes and carries this stage's tags"
                )),
            "{plan}"
        );
        app(3).deploy(&options).await.unwrap();
        assert_eq!(
            read_mapping(&client, uuid).await.function_arn(),
            Some(alias)
        );
        app(3).destroy(&options).await.unwrap();
    })
    .await
    .unwrap();
}

async fn echo_job(_: &(), job: jobs::Job) -> spelter::Result<String> {
    Ok(job.body)
}

#[path = "../../notes/tests/kill/mod.rs"]
mod kill;

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn replacing_a_queue_moves_the_old_mapping_despite_environment_drift() {
    with_local_bootstrap(async {
        let config = spelter_aws::emulator::config().await.unwrap();
        let client = aws_sdk_lambda::Client::new(&config);
        let state = MemoryState::new();
        let options = Options::stage("oldqueue");
        let deployed = consumer(&state, 128).deploy(&options).await.unwrap();
        let uuid = deployed.resources["ConsumeSubscription"]["uuid"]
            .as_str()
            .unwrap();
        let alias = deployed.resources["Consume"]["arn"].as_str().unwrap();
        point_back(&client, uuid, alias).await;
        client
            .update_function_configuration()
            .function_name(deployed.resources["Consume"]["name"].as_str().unwrap())
            .environment(
                aws_sdk_lambda::types::Environment::builder()
                    .variables("DRIFT", "yes")
                    .build(),
            )
            .send()
            .await
            .unwrap();
        let trace = kill::after(1000, &config);
        let update = Stack::new("jobs")
            .state(state)
            .provide(spelter_aws::Aws::from_config(trace.config.clone()))
            .program(|cx| async move {
                cx.add(
                    lambda::Function::new("Consume")
                        .handler(brief)
                        .timeout(10u32),
                );
                Ok(())
            });
        let plan = update.plan(&options).await.unwrap().to_string();
        assert!(
            plan.lines()
                .any(|line| line.contains(uuid) && line.contains("so this deploy points it at")),
            "{plan}"
        );
        update.deploy(&options).await.unwrap();
        let calls = trace.seen.lock().unwrap().clone();
        let mut before_change = calls
            .iter()
            .take_while(|op| op.as_str() != "UpdateFunctionConfiguration");
        assert!(
            before_change.any(|op| op.starts_with("PUT ") && op.ends_with(uuid)),
            "{calls:?}"
        );
        update.destroy(&options).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn adoption_respects_the_stack_and_stage_on_aws_resources() -> spelter::Result<()> {
    use spelter::ResourceExt;
    use spelter_aws::{logs, s3};
    let config = spelter_aws::emulator::config().await?;
    let name = format!("owned-{}", std::process::id());
    let app = |stack: &str| {
        let name = name.clone();
        Stack::new(stack)
            .provide(spelter_aws::Aws::from_config(config.clone()))
            .state(MemoryState::new())
            .program(move |cx| {
                let name = name.clone();
                async move {
                    cx.add(s3::Bucket::new("Bucket").name(name.clone()));
                    cx.add(sqs::Queue::<String>::new("Queue").name(name.clone()));
                    cx.add(logs::Group::new("Group", name).destroy());
                    Ok(())
                }
            })
    };
    let options = Options::stage("test");
    let owner = app("first");
    owner.deploy(&options).await?;
    for (stack, stage) in [("second", "test"), ("first", "other")] {
        let mut adopt = Options::stage(stage);
        adopt.adopt = true;
        let error = app(stack).plan(&adopt).await.err().unwrap().to_string();
        for resource in ["Bucket", "Queue", "Group"] {
            assert!(error.contains(resource), "{error}");
        }
        assert!(error.contains("held by stack first, stage test"), "{error}");
    }
    owner.destroy(&options).await?;
    Ok(())
}
