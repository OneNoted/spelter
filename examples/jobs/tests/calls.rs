use spelter::{Options, Stack};
use spelter_aws::lambda::Build;

#[tokio::test]
async fn the_http_entry_can_only_invoke_the_publisher() {
    let app = Stack::new("jobs").program(|cx| async move { jobs::declare(&cx, Build::default()) });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    let submit = doc
        .resource("Submit")
        .expect("the queue needs an HTTP entry point");
    assert_eq!(
        submit.upstream().into_iter().collect::<Vec<_>>(),
        ["Publish"]
    );
    let grant = &submit.inputs.given[""];
    assert_eq!(grant.capability, "AWS.Lambda.InvokeFunction");
    assert_eq!(grant.on, ["Publish"]);
    let serialized = spelter::serde_json::to_value(&grant.allow).unwrap();
    assert_eq!(
        serialized[0]["actions"],
        spelter::serde_json::json!(["lambda:InvokeFunction"])
    );
    assert_eq!(
        serialized[0]["resources"],
        spelter::serde_json::json!([{"$ref":["Publish","arn"]}])
    );
}

#[tokio::test]
async fn the_same_handler_can_send_directly_with_only_the_queue_grant() {
    use spelter_aws::{lambda::Function, sqs::SendMessage};

    let app = Stack::new("direct").program(|cx| async move {
        cx.add(Function::new("Submit").http(jobs::submit::<SendMessage<jobs::Jobs>>));
        Ok(spelter::outputs! {})
    });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    assert!(doc.resource("Publish").is_none());
    assert!(doc.resource("Jobs").is_some());
    let submit = doc.resource("Submit").unwrap();
    assert_eq!(submit.upstream().into_iter().collect::<Vec<_>>(), ["Jobs"]);
    let grant = &submit.inputs.given[""];
    assert_eq!(grant.on, ["Jobs"]);
    assert_eq!(
        spelter::serde_json::to_value(&grant.allow).unwrap()[0]["actions"],
        spelter::serde_json::json!(["sqs:SendMessage"])
    );
}

#[tokio::test]
async fn a_pipe_binds_the_input_queue_and_the_output_separately() {
    use spelter_aws::{lambda::Function, sqs};
    spelter::declare! {
        Archive: sqs::Queue = sqs::Queue::new("Archive");
    }

    let app = Stack::new("archive").program(|cx| async move {
        sqs::QueueEventSource::<jobs::Jobs>::pipe::<jobs::Job, sqs::SendMessage<Archive>>(
            &cx,
            "Delivery",
            Function::new("Forward"),
        );
        Ok(spelter::outputs! {})
    });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    let relay = doc.resource("Forward").unwrap();
    let grants = &relay.inputs.given;
    assert_eq!(grants.len(), 2);
    assert_eq!(grants["0"].capability, "AWS.SQS.QueueEventSource");
    assert_eq!(grants["0"].on, ["Jobs"]);
    assert_eq!(grants["1"].capability, "AWS.SQS.SendMessage");
    assert_eq!(grants["1"].on, ["Archive"]);
    assert_eq!(
        doc.resource("Delivery")
            .unwrap()
            .upstream()
            .into_iter()
            .collect::<Vec<_>>(),
        ["Forward", "Jobs"]
    );
}

#[tokio::test]
async fn a_pipe_retries_only_the_messages_it_could_not_forward() {
    use spelter::serde_json::{self, json};
    use spelter_aws::sqs::Batch;
    use std::sync::Mutex;

    struct Recorder(Mutex<Vec<String>>);
    impl spelter::EventSink<jobs::Job> for Recorder {
        type Receipt = ();
        async fn emit(&self, job: jobs::Job) -> spelter::Result<()> {
            if job.body == "busy" {
                return Err(spelter::Error::msg("unavailable"));
            }
            self.0.lock().unwrap().push(job.body);
            Ok(())
        }
    }

    let recorder = Recorder(Mutex::new(Vec::new()));
    let record = |id, body: &str| json!({"messageId":id, "body":json!({"body":body}).to_string()});
    let batch: Batch = serde_json::from_value(json!({"Records":[
        record("a", "first"), record("b", "busy"), {"messageId":"c", "body":"{"}, record("d", "last")
    ]})).unwrap();
    let reply = batch.forward::<jobs::Job>(&recorder).await;
    assert_eq!(recorder.0.into_inner().unwrap(), ["first", "last"]);
    assert_eq!(
        serde_json::to_value(reply).unwrap(),
        json!({"batchItemFailures":[
            {"itemIdentifier":"b"}, {"itemIdentifier":"c"}
        ]})
    );
}
