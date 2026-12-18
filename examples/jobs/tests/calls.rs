use spelter::serde_json::{self, json};
use spelter::{Options, Stack};
use spelter_aws::{lambda, sqs};

#[tokio::test]
async fn the_http_entry_can_only_invoke_the_publisher() {
    let app = Stack::new("jobs").program(jobs::stack);
    let doc = app.document(&Options::stage("test")).await.unwrap();
    let submit = doc
        .resource("Submit")
        .expect("the queue needs an HTTP entry point");
    assert_eq!(
        submit.upstream().into_iter().collect::<Vec<_>>(),
        ["Publish"]
    );
    assert_eq!(submit.inputs.given.len(), 1);
    let grant = &submit.inputs.given["publish"];
    assert_eq!(grant.capability, "AWS.Lambda.InvokeFunction");
    assert_eq!(grant.on, ["Publish"]);
    let serialized = serde_json::to_value(&grant.allow).unwrap();
    assert_eq!(serialized[0]["actions"], json!(["lambda:InvokeFunction"]));
    assert_eq!(
        serialized[0]["resources"],
        json!([{"$ref":["Publish","arn"]}])
    );
}

/// The same request handling, handed the queue instead of the publisher,
/// needs only the queue's grant.
#[tokio::test]
async fn the_same_handler_can_send_directly_with_only_the_queue_grant() {
    #[derive(spelter::Bindings)]
    struct SubmitDeps {
        jobs: sqs::Send<jobs::Jobs>,
    }

    async fn submit(
        deps: &SubmitDeps,
        request: lambda::Request,
    ) -> Result<lambda::Response<String>, lambda::Error> {
        jobs::accept(&deps.jobs, request).await
    }

    let app = Stack::new("direct").program(|cx| async move {
        cx.add(lambda::Function::new("Submit").handler(submit));
        Ok(spelter::outputs! {})
    });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    assert!(doc.resource("Publish").is_none());
    assert!(doc.resource("Jobs").is_some());
    let submit = doc.resource("Submit").unwrap();
    assert_eq!(submit.upstream().into_iter().collect::<Vec<_>>(), ["Jobs"]);
    let grant = &submit.inputs.given["jobs"];
    assert_eq!(grant.on, ["Jobs"]);
    assert_eq!(
        serde_json::to_value(&grant.allow).unwrap()[0]["actions"],
        json!(["sqs:SendMessage"])
    );
}

/// A consumer's bindings and what its queue needs are granted apart, and
/// its event source mapping is declared with it.
#[tokio::test]
async fn a_consumer_is_granted_its_queue_beside_its_bindings_and_declares_its_mapping() {
    let app = Stack::new("jobs").program(jobs::stack);
    let doc = app.document(&Options::stage("test")).await.unwrap();
    let consume = doc.resource("Consume").unwrap();
    let grants = &consume.inputs.given;
    assert_eq!(grants.len(), 2);
    assert_eq!(grants["@event"].capability, "AWS.SQS.QueueEventSource");
    assert_eq!(grants["@event"].on, ["Jobs"]);
    assert_eq!(
        serde_json::to_value(&grants["@event"].allow).unwrap()[0]["actions"],
        json!([
            "sqs:ReceiveMessage",
            "sqs:DeleteMessage",
            "sqs:GetQueueAttributes"
        ])
    );
    assert_eq!(grants["archive"].capability, "AWS.S3.PutObject");
    assert_eq!(grants["archive"].on, ["Archive"]);
    let mapping = doc.resource("ConsumeSubscription").unwrap();
    assert_eq!(mapping.kind, "AWS.Lambda.EventSourceMapping");
    assert_eq!(
        mapping.upstream().into_iter().collect::<Vec<_>>(),
        ["Consume", "Jobs"]
    );
    // Nothing adds the archive, so it is declared at the root, before the
    // consumer that writes to it. Each function brings its log group,
    // named after it, so deployed after it.
    let ids: Vec<_> = doc.resources.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "Jobs",
            "Publish",
            "PublishLogs",
            "Submit",
            "SubmitLogs",
            "Archive",
            "Consume",
            "ConsumeSubscription",
            "ConsumeLogs"
        ]
    );
    let logs = doc.resource("ConsumeLogs").unwrap();
    assert_eq!(logs.kind, "AWS.Logs.LogGroup");
    assert_eq!(logs.upstream().into_iter().collect::<Vec<_>>(), ["Consume"]);
}

/// A consumer whose bindings are one capability keeps it beside the queue.
#[tokio::test]
async fn a_consumer_given_one_capability_keeps_it_beside_its_queue() {
    spelter::declare! {
        Forwarded: sqs::Queue<jobs::Job> = sqs::Queue::new("Forwarded");
    }

    async fn forward(
        next: &sqs::Send<Forwarded>,
        batch: sqs::Batch<jobs::Jobs>,
    ) -> sqs::BatchResponse {
        batch
            .process(|message| async move { next.send(&message.body).await.map(drop) })
            .await
    }

    let app = Stack::new("forward").program(|cx| async move {
        cx.add(lambda::Function::new("Forward").handler(forward));
        Ok(spelter::outputs! {})
    });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    let grants = &doc.resource("Forward").unwrap().inputs.given;
    assert_eq!(grants.len(), 2);
    assert_eq!(grants["@event"].on, ["Jobs"]);
    assert_eq!(grants["@handler"].capability, "AWS.SQS.SendMessage");
    assert_eq!(grants["@handler"].on, ["Forwarded"]);
    assert_eq!(
        doc.resource("ForwardSubscription")
            .unwrap()
            .upstream()
            .into_iter()
            .collect::<Vec<_>>(),
        ["Forward", "Jobs"]
    );
}

#[tokio::test]
async fn a_batch_retries_only_the_messages_it_could_not_process() {
    let record = |id, body: &str| json!({"messageId":id, "body":json!({"body":body}).to_string()});
    let batch = sqs::Batch::<jobs::Jobs>::from_event(json!({"Records":[
        record("a", "first"), record("b", "busy"), {"messageId":"c", "body":"{"}, record("d", "last")
    ]}))
    .unwrap();
    assert_eq!(batch.len(), 4);
    let mut processed = Vec::new();
    let reply = batch
        .process(|message| {
            let busy = message.body.body == "busy";
            if !busy {
                processed.push(message.body.body);
            }
            async move {
                match busy {
                    true => Err("unavailable"),
                    false => Ok(()),
                }
            }
        })
        .await;
    assert_eq!(processed, ["first", "last"]);
    assert_eq!(
        serde_json::to_value(reply).unwrap(),
        json!({"batchItemFailures":[
            {"itemIdentifier":"b"}, {"itemIdentifier":"c"}
        ]})
    );
}

async fn drain(_: &(), batch: sqs::Batch<jobs::Jobs>) -> sqs::BatchResponse {
    batch
        .process(|_| async { Ok::<_, lambda::Error>(()) })
        .await
}

/// A consumer's mapping is declared as the consumer is: with the same
/// provider configuration, kept when the consumer is kept, and renamed
/// when it is renamed.
#[tokio::test]
async fn a_consumers_mapping_follows_the_consumer() {
    use spelter::ResourceExt;

    let app = Stack::new("jobs")
        .provide_as("west", spelter_aws::Aws::default())
        .program(|cx| async move {
            cx.add(
                lambda::Function::new("Drain")
                    .handler(drain)
                    .provider("west")
                    .retain()
                    .renamed_from("Sink"),
            );
            Ok(spelter::outputs! {})
        });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    let mapping = doc.resource("DrainSubscription").unwrap();
    assert_eq!(mapping.provider.name.as_deref(), Some("west"));
    assert!(mapping.on_removal.retains());
    assert_eq!(mapping.former, ["SinkSubscription"]);
    // The queue is not the consumer's companion: it keeps the default.
    assert_eq!(doc.resource("Jobs").unwrap().provider.name, None);
}

/// A consumer that named its mapping itself says what it was called.
#[tokio::test]
async fn a_consumer_names_what_its_mapping_was_called() {
    let app = Stack::new("jobs").program(|cx| async move {
        cx.scope("team").add(
            lambda::Function::new("Drain")
                .handler(drain)
                .subscription_renamed_from("Delivery"),
        );
        Ok(spelter::outputs! {})
    });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    assert_eq!(
        doc.resource("team/DrainSubscription").unwrap().former,
        ["team/Delivery"]
    );
}

/// How messages are batched is said on the consumer, and its mapping is
/// handed both timeouts so that planning can compare them.
#[tokio::test]
async fn a_consumer_says_how_its_queue_delivers() {
    let app = Stack::new("jobs").program(|cx| async move {
        cx.add(
            lambda::Function::new("Drain")
                .handler(drain)
                .timeout(20u32)
                .batch_size(50u32)
                .batch_window(5u32)
                .max_concurrency(4u32),
        );
        Ok(spelter::outputs! {})
    });
    let doc = app.document(&Options::stage("test")).await.unwrap().write();
    let mapping = doc["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "DrainSubscription")
        .unwrap();
    assert_eq!(
        mapping["props"],
        json!({
            "queue_arn": {"$ref": ["Jobs", "arn"]},
            "function_arn": {"$ref": ["Drain", "arn"]},
            "function_timeout": {"$ref": ["Drain", "timeout"]},
            "visibility_timeout": {"$ref": ["Jobs", "visibility_timeout"]},
            "batch_size": 50,
            "batch_window": 5,
            "max_concurrency": 4,
        })
    );
}
